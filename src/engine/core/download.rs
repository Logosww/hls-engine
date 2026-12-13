use super::*;
use crate::crypto::key::KeyFuture;
use std::sync::atomic::Ordering::{Acquire, Relaxed};
use std::task::Poll;
use zeroize::Zeroizing;

type DownloadResult = ResourceResult<Zeroizing<Vec<u8>>>;
fn buffered(result: &DownloadResult) -> u64 {
    result.as_ref().map_or(0, |bytes| bytes.len() as u64)
}
enum DownloadState {
    // The mutex makes the scheduler Sync while Engine is borrowed by output
    // callbacks. Only the owning writer polls these futures, through &mut self.
    Pending(std::sync::Mutex<KeyFuture<DownloadResult>>),
    Ready(DownloadResult),
}
struct Download {
    descriptor: SegmentDescriptor,
    reserved: u64,
    state: DownloadState,
}

/// Speculative transport state is owned by the writer future and never archived.
/// Descriptors stay in the admission queue until normal ordered consumption.
pub(super) struct Downloads {
    shared: Arc<Shared>,
    slots: Vec<Download>,
}
impl Drop for Downloads {
    fn drop(&mut self) {
        self.clear();
    }
}
impl Downloads {
    pub(super) fn new(session: &SessionCore) -> Self {
        Self {
            shared: session.shared.clone(),
            slots: vec![],
        }
    }
    pub(super) fn clear(&mut self) {
        {
            // Close before dropping futures, including on writer abort or failure.
            let mut state = self.shared.inner.lock().unwrap();
            state.window_activity = WindowActivity::Closed;
            let stats = &mut state.downloads;
            *stats = EngineDownloadStats {
                peak_buffered_bytes: stats.peak_buffered_bytes,
                ..Default::default()
            };
        }
        // A source future's destructor may re-enter the handle.
        self.slots.clear();
    }
    fn remove(&mut self, index: usize, stats: &mut EngineDownloadStats) -> DownloadState {
        let slot = self.slots.remove(index);
        stats.reserved_bytes -= slot.reserved;
        match &slot.state {
            DownloadState::Pending(_) => stats.in_flight -= 1,
            DownloadState::Ready(result) => {
                stats.ready -= 1;
                stats.buffered_bytes -= buffered(result);
            }
        }
        slot.state
    }

    // The target check and reservation share the setter's lock. Only construct
    // an inert future here. Its first poll and eventual drop must be unlocked.
    fn enqueue(
        &mut self,
        session: &SessionCore,
        input: usize,
        request: ResourceRequest,
        reserved: u64,
        stats: &mut EngineDownloadStats,
    ) {
        let resources = session.resources.clone();
        let source = session.sources[input].0.clone();
        self.slots.push(Download {
            descriptor: request.segment().clone(),
            reserved,
            state: DownloadState::Pending(std::sync::Mutex::new(Box::pin(async move {
                resources.download(source, &request).await
            }))),
        });
        stats.in_flight += 1;
        stats.reserved_bytes += reserved;
    }

    fn fits(&self, state: &State, reserved: u64) -> bool {
        let target = state.window;
        target.concurrency() > 1
            && self.slots.len() < target.concurrency()
            && target
                .buffer_bytes()
                .checked_sub(state.downloads.reserved_bytes)
                .is_some_and(|remaining| reserved <= remaining)
    }

    fn prefetch(&mut self, session: &SessionCore, input: usize, initial: bool) -> EngineResult<()> {
        // A hit remains consumable even above both limits. Recheck each new
        // reservation, since another handle can resize between candidates.
        for index in 0.. {
            let mut state = session.shared.inner.lock().unwrap();
            session.check()?;
            let suspended = state.paused || state.blocked;
            if index == 0 {
                // Arm and acknowledge under the setter lock. Any later growth
                // queues another pass, even during a reentrant Source poll.
                state.window_activity = WindowActivity::Reading;
                if !suspended {
                    self.shared.signal.refill.store(false, Relaxed);
                }
            }
            if suspended
                || (!initial && state.reason.is_some())
                || index >= state.window.concurrency()
                || self.slots.len() >= state.window.concurrency()
            {
                break;
            }
            let Some(candidate) = state.lanes[input].queue.get(index) else {
                break;
            };
            if candidate.gap() || self.slots.iter().any(|slot| slot.descriptor == *candidate) {
                continue;
            }
            // Defer a future descriptor's validation error to ordered consumption.
            let Ok(request) = ResourceRequest::from_descriptor(candidate.clone(), false) else {
                break;
            };
            let Ok(reserved) = session.options.resources.request_size(&request) else {
                break;
            };
            if !self.fits(&state, reserved) {
                break;
            }
            self.enqueue(session, input, request, reserved, &mut state.downloads);
        }
        Ok(())
    }

    /// None hands the current demand to the serial path. The single writer
    /// finishes that read before it can open another window.
    pub(super) async fn read(
        &mut self,
        session: &SessionCore,
        input: usize,
        request: &ResourceRequest,
    ) -> EngineResult<Option<Zeroizing<Vec<u8>>>> {
        let descriptor = request.segment();
        if !self.slots.iter().any(|slot| slot.descriptor == *descriptor) {
            loop {
                let mut state = session.shared.inner.lock().unwrap();
                session.check()?;
                if state.window.concurrency() == 1 && self.slots.is_empty() {
                    return Ok(None);
                }
                let reserved = session
                    .options
                    .resources
                    .request_size(request)
                    .map_err(resource_error)?;
                if self.fits(&state, reserved) {
                    self.enqueue(
                        session,
                        input,
                        request.clone(),
                        reserved,
                        &mut state.downloads,
                    );
                    break;
                }
                // Only a missing demand may evict speculative work. A valid
                // parallel target always fits one resource in an empty window.
                let evicted = self.remove(self.slots.len() - 1, &mut state.downloads);
                drop(state);
                drop(evicted);
            }
        }

        let mut initial = true;
        std::future::poll_fn(|cx| {
            if initial || self.shared.signal.refill.load(Acquire) {
                self.prefetch(session, input, initial)?;
                initial = false;
            }
            for slot in &mut self.slots {
                session.check()?;
                if let DownloadState::Pending(future) = &mut slot.state
                    && let Poll::Ready(result) = future.get_mut().unwrap().as_mut().poll(cx)
                {
                    let bytes = buffered(&result);
                    slot.state = DownloadState::Ready(result);
                    let stats = &mut self.shared.inner.lock().unwrap().downloads;
                    stats.in_flight -= 1;
                    stats.ready += 1;
                    stats.buffered_bytes += bytes;
                    stats.peak_buffered_bytes = stats.peak_buffered_bytes.max(stats.buffered_bytes);
                }
            }
            let index = self
                .slots
                .iter()
                .position(|slot| slot.descriptor == *descriptor)
                .expect("demanded download is retained");
            if matches!(self.slots[index].state, DownloadState::Ready(_)) {
                let slot = {
                    let mut state = session.shared.inner.lock().unwrap();
                    state.window_activity = WindowActivity::Idle;
                    self.remove(index, &mut state.downloads)
                };
                let DownloadState::Ready(result) = slot else {
                    unreachable!()
                };
                Poll::Ready(result.map(Some).map_err(resource_error))
            } else {
                Poll::Pending
            }
        })
        .await
    }
}
