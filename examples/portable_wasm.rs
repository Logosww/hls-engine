#![cfg(target_arch = "wasm32")]
//! Promise-backed lease. Run scripts/test_portable_wasm.mjs for the JS side.
#[allow(dead_code)]
#[path = "portable_demo.rs"]
mod demo;
use hls_engine::*;
use js_sys::{Array, Function, Promise, Uint8Array};
use std::cell::RefCell;
use wasm_bindgen::prelude::*;
use wasm_bindgen_futures::JsFuture;

struct Lease(Function);
fn decode_error(value: JsValue) -> StoreError {
    match value.as_string().as_deref() {
        Some("conflict") => StoreError::Conflict,
        Some("quota") => StoreError::Quota,
        Some("corrupt") => StoreError::Corruption,
        _ => StoreError::Uncertain,
    }
}
fn decimal(value: JsValue) -> Result<u64, StoreError> {
    let s = value.as_string().ok_or(StoreError::Unsupported)?;
    if !s.bytes().all(|b| b.is_ascii_digit()) {
        return Err(StoreError::Unsupported);
    }
    s.parse().map_err(|_| StoreError::Unsupported)
}
fn payload(value: JsValue, limit: usize) -> Result<Uint8Array, StoreError> {
    let data = value
        .dyn_into::<Uint8Array>()
        .map_err(|_| StoreError::Corruption)?;
    if data.length() as usize > limit {
        return Err(StoreError::Corruption);
    }
    Ok(data)
}
impl Lease {
    async fn call(&self, op: &str, n: u64, arg: JsValue) -> Result<JsValue, StoreError> {
        let result = self
            .0
            .call3(&JsValue::NULL, &op.into(), &n.to_string().into(), &arg)
            .map_err(decode_error)?;
        let promise = result
            .dyn_into::<Promise>()
            .map_err(|_| StoreError::Unsupported)?;
        JsFuture::from(promise).await.map_err(decode_error)
    }
}
impl RecoveryStore for Lease {
    fn inspect(&mut self, limit: usize) -> StoreFuture<'_, StoreStatus> {
        Box::pin(async move {
            let values = self
                .call("inspect", limit as u64, JsValue::NULL)
                .await?
                .dyn_into::<Array>()
                .map_err(|_| StoreError::Unsupported)?;
            let object = values.get(0).as_string().ok_or(StoreError::Unsupported)?;
            let length = values.get(1);
            let archive = values.get(2);
            let flag = |i| values.get(i).as_bool().ok_or(StoreError::Unsupported);
            Ok(StoreStatus {
                identity: StoreIdentity::new(b"js-demo", object.as_bytes())
                    .map_err(|_| StoreError::Unsupported)?,
                length: if length.is_null() {
                    None
                } else {
                    Some(decimal(length)?)
                },
                archive: if archive.is_null() {
                    None
                } else {
                    Some(payload(archive, limit)?.to_vec())
                },
                sealed: flag(3)?,
                exclusive: flag(4)?,
                readable: flag(5)?,
                truncatable: flag(6)?,
                atomic_checkpoints: flag(7)?,
                exact_u64: flag(8)?,
                durability: CheckpointDurability::Flush,
            })
        })
    }
    fn create(&mut self) -> StoreFuture<'_, ()> {
        Box::pin(async move { self.call("create", 0, JsValue::NULL).await.map(drop) })
    }
    fn read_at<'a>(&'a mut self, pos: u64, out: &'a mut [u8]) -> StoreFuture<'a, usize> {
        Box::pin(async move {
            let data = payload(
                self.call("read", pos, (out.len() as u32).into()).await?,
                out.len(),
            )?;
            let n = data.length() as usize;
            data.copy_to(&mut out[..n]);
            Ok(n)
        })
    }
    fn truncate(&mut self, n: u64) -> StoreFuture<'_, ()> {
        Box::pin(async move { self.call("truncate", n, JsValue::NULL).await.map(drop) })
    }
    fn append<'a>(&'a mut self, pos: u64, bytes: &'a [u8]) -> StoreFuture<'a, usize> {
        Box::pin(async move {
            let n = decimal(
                self.call("append", pos, Uint8Array::from(bytes).into())
                    .await?,
            )?;
            usize::try_from(n).map_err(|_| StoreError::Corruption)
        })
    }
    fn persist(&mut self, n: u64, _: CheckpointDurability) -> StoreFuture<'_, ()> {
        Box::pin(async move { self.call("persist", n, JsValue::NULL).await.map(drop) })
    }
    fn commit_checkpoint<'a>(
        &'a mut self,
        expected: u64,
        cp: &'a PortableCheckpoint,
    ) -> StoreFuture<'a, ()> {
        Box::pin(async move {
            self.call(
                "commit",
                expected,
                Uint8Array::from(cp.to_bytes().as_slice()).into(),
            )
            .await
            .map(drop)
        })
    }
    fn seal<'a>(&'a mut self, cp: &'a PortableCheckpoint) -> StoreFuture<'a, ()> {
        Box::pin(async move {
            self.call(
                "seal",
                cp.bytes_written(),
                Uint8Array::from(cp.prefix_sha256().as_slice()).into(),
            )
            .await
            .map(drop)
        })
    }
}
use demo::profile;
fn error(e: EngineError) -> JsValue {
    format!("{:?} {:?}", e.kind(), e.store_error()).into()
}
#[wasm_bindgen]
pub async fn baseline(name: String) -> Result<Vec<u8>, JsValue> {
    profile(&name)
        .session(None, demo::options(), "v1", true)
        .map_err(error)?
        .into_bytes(4 << 20, OutputFormat::FragmentedMp4)
        .await
        .map(|v| v.0)
        .map_err(error)
}
#[wasm_bindgen]
pub struct PortableRecorder {
    session: RefCell<Option<EngineSession>>,
    handle: EngineHandle,
}
#[wasm_bindgen]
impl PortableRecorder {
    #[wasm_bindgen(constructor)]
    pub fn new(name: String, archive: Option<Vec<u8>>) -> Result<Self, JsValue> {
        let session = profile(&name)
            .session(archive.as_deref(), demo::options(), "v1", true)
            .map_err(error)?;
        Ok(Self {
            handle: session.handle(),
            session: RefCell::new(Some(session)),
        })
    }
    pub fn cancel(&self) {
        self.handle.cancel();
    }
    pub async fn run(&self, host: Function) -> Result<String, JsValue> {
        let s = self
            .session
            .borrow_mut()
            .take()
            .ok_or_else(|| JsValue::from_str("closed"))?;
        let report = s
            .write_recoverable_to_store(&mut Lease(host), CheckpointDurability::Flush)
            .await
            .map_err(error)?;
        Ok(report.media().inputs()[0].downloaded_bytes().to_string())
    }
}
