//! In-memory crash simulation. Flush only, no power-loss guarantees.
use hls_engine::{crypto::key::*, playlist::*, *};
use sha2::{Digest, Sha256};
use std::sync::Arc;

pub struct Clock;
impl KeyClock for Clock {
    fn now(&self) -> u64 {
        0
    }
}
pub struct Wait;
impl EngineWait for Wait {
    #[cfg(not(target_arch = "wasm32"))]
    fn wait(
        &self,
        d: std::time::Duration,
    ) -> std::pin::Pin<Box<dyn std::future::Future<Output = ()> + Send + '_>> {
        Box::pin(tokio::time::sleep(d))
    }
    #[cfg(target_arch = "wasm32")]
    fn wait(
        &self,
        _: std::time::Duration,
    ) -> std::pin::Pin<Box<dyn std::future::Future<Output = ()> + '_>> {
        Box::pin(std::future::pending())
    }
}
pub struct Keys(pub &'static str);
impl KeyProvider for Keys {
    fn resolve(&self, _: KeyRequest) -> KeyFuture<KeyResolution> {
        let version = self.0;
        Box::pin(async move {
            assert_ne!(version, "offline");
            KeyResolution::Available(
                AvailableKey::aes128(SecretKey::new(vec![0x5a; 16]).unwrap()).with_version(version),
            )
        })
    }
}
pub fn id(name: &str) -> InputId {
    InputId::new(name).unwrap()
}
pub fn options() -> EngineOptions {
    EngineOptions::default()
        .with_mode(EngineMode::Vod)
        .with_waiter(Arc::new(Wait), std::time::Duration::from_secs(2))
}

pub const VIDEO: [&[u8]; 3] = [
    include_bytes!("../tests/fixtures/media/ts_avc_video_only/seg0.ts"),
    include_bytes!("../tests/fixtures/media/ts_avc_video_only/seg1.ts"),
    include_bytes!("../tests/fixtures/media/ts_avc_video_only/seg2.ts"),
];
const AUDIO: [&[u8]; 4] = [
    include_bytes!("../tests/fixtures/media/fmp4_aac_audio_only/seg0.m4s"),
    include_bytes!("../tests/fixtures/media/fmp4_aac_audio_only/seg1.m4s"),
    include_bytes!("../tests/fixtures/media/fmp4_aac_audio_only/seg2.m4s"),
    include_bytes!("../tests/fixtures/media/fmp4_aac_audio_only/seg3.m4s"),
];

#[derive(Default)]
pub struct Fixture {
    pub audio: bool,
    pub audio_only: bool,
    pub fmp4: bool,
    pub embedded: bool,
    pub encrypted: bool,
    pub missing: bool,
    pub changed: bool,
}
pub fn profile(name: &str) -> Fixture {
    Fixture {
        audio: name == "external" || name == "aes",
        audio_only: name == "audio",
        fmp4: name == "fmp4",
        embedded: name == "embedded",
        encrypted: name == "aes",
        ..Default::default()
    }
}
impl Fixture {
    pub fn session(
        &self,
        archive: Option<&[u8]>,
        options: EngineOptions,
        version: &'static str,
        feed: bool,
    ) -> EngineResult<EngineSession> {
        let checkpoint = archive.map(PortableCheckpoint::from_bytes).transpose()?;
        let online = feed && !checkpoint.as_ref().is_some_and(|c| c.is_finalizing());
        let mut snapshots = vec![];
        let mut input = |name: &str, audio: bool| {
            let mut source = MemorySource::new();
            if online {
                let mut text = String::from("#EXTM3U\n#EXT-X-TARGETDURATION:3\n");
                if self.encrypted {
                    text.push_str("#EXT-X-KEY:METHOD=AES-128,URI=\"key?private=token\",IV=0x00000000000000000000000000000000\n");
                }
                let mut resource = |path: &str, bytes: &[u8]| {
                    use aes::cipher::{BlockEncryptMut, KeyIvInit, block_padding::Pkcs7};
                    let mut data = bytes.to_vec();
                    if self.changed && !audio {
                        data[10] ^= 1;
                    }
                    if self.encrypted {
                        data.resize(bytes.len() + 16, 0);
                        let cipher =
                            cbc::Encryptor::<aes::Aes128>::new(&[0x5a; 16].into(), &[0; 16].into());
                        let len = cipher
                            .encrypt_padded_mut::<Pkcs7>(&mut data, bytes.len())
                            .unwrap()
                            .len();
                        data.truncate(len);
                    }
                    if !self.missing {
                        source = std::mem::take(&mut source)
                            .segment(format!("https://fixture.test/{path}"), data);
                    }
                };
                let segments: &[&[u8]] = if audio {
                    text.push_str("#EXT-X-MAP:URI=\"init.fmp4\"\n");
                    resource(
                        "init.fmp4",
                        include_bytes!("../tests/fixtures/media/fmp4_aac_audio_only/init.fmp4"),
                    );
                    &AUDIO
                } else if self.fmp4 {
                    text.push_str("#EXT-X-MAP:URI=\"init.fmp4\"\n");
                    resource(
                        "init.fmp4",
                        include_bytes!("../tests/fixtures/media/fmp4_avc_nal2_multirun/init.fmp4"),
                    );
                    &[include_bytes!(
                        "../tests/fixtures/media/fmp4_avc_nal2_multirun/seg0.m4s"
                    )]
                } else if self.embedded {
                    &[include_bytes!(
                        "../tests/fixtures/media/ts_avc_regular/seg0.ts"
                    )]
                } else {
                    &VIDEO
                };
                for (i, bytes) in segments.iter().enumerate() {
                    let path = format!("{i}?private=token");
                    text.push_str(&format!("#EXTINF:2,\n{path}\n"));
                    resource(&path, bytes);
                }
                text.push_str("#EXT-X-ENDLIST\n");
                let snapshot = parse_playlist_snapshot(
                    &TextResource {
                        content: text,
                        location: SourceLocation::Url(
                            url::Url::parse("https://fixture.test/list").unwrap(),
                        ),
                    },
                    PlaylistContext::new(id(name), 0),
                )
                .unwrap();
                snapshots.push((id(name), snapshot));
            }
            EngineInput::new(id(name), Arc::new(source))
        };
        let mut inputs = EngineInputs::new(
            input("primary", self.audio_only),
            if self.audio {
                EmbeddedAudio::Exclude
            } else {
                EmbeddedAudio::Keep
            },
        );
        if self.audio {
            inputs = inputs.with_audio(input("audio", true), TrackMetadata::new("en", "English"));
        }
        let keys = KeySession::new(
            "demo",
            "auth",
            Arc::new(Keys(version)),
            Arc::new(Clock),
            KeySessionOptions::default(),
        )
        .unwrap();
        let session = if let Some(cp) = checkpoint {
            EngineSession::restore_portable(inputs, keys, options, cp)?
        } else {
            EngineSession::new(inputs, keys, options)?
        };
        for (id, snapshot) in snapshots {
            session.handle().accept_snapshot(&id, &snapshot)?;
        }
        Ok(session)
    }
}

// The mutable borrow is the exclusive lease. A shared backend must also fence
// every delayed operation at the point where it would change the object.
#[derive(Default, Clone)]
pub struct MemoryStore {
    pub data: Option<Vec<u8>>,
    pub archive: Option<Vec<u8>>,
    pub revision: u64,
    pub persisted: u64,
    pub sealed: bool,
    pub fault: Option<(&'static str, u64)>,
    pub revoked: bool,
    pub revoke_after_read: bool,
    pub imprecise: bool,
    pub other: bool,
    pub log: Vec<String>,
    pub chunk: Option<usize>,
    pub largest: usize,
    pub observe: Option<EngineHandle>,
    pub stall: bool,
}
impl MemoryStore {
    pub fn checkpoint(&self) -> PortableCheckpoint {
        PortableCheckpoint::from_bytes(self.archive.as_ref().unwrap()).unwrap()
    }
    fn event(&mut self, name: &str, position: u64) -> Result<(), StoreError> {
        self.log
            .push(format!("{name} r{} @{position}", self.revision));
        if self.revoked {
            return Err(StoreError::Conflict);
        }
        if self.fault == Some((name, self.revision)) {
            self.fault = None;
            return Err(if name == "append" {
                StoreError::Quota
            } else {
                StoreError::Uncertain
            });
        }
        Ok(())
    }
    pub async fn run(&mut self, fixture: &Fixture) -> EngineResult<EngineReport> {
        fixture
            .session(self.archive.as_deref(), options(), "v1", true)?
            .write_recoverable_to_store(self, CheckpointDurability::Flush)
            .await
    }
}
impl RecoveryStore for MemoryStore {
    fn inspect(&mut self, limit: usize) -> StoreFuture<'_, StoreStatus> {
        Box::pin(async move {
            self.event("inspect", 0)?;
            if self.archive.as_ref().is_some_and(|a| a.len() > limit) {
                return Err(StoreError::Unsupported);
            }
            Ok(StoreStatus {
                identity: StoreIdentity::new(
                    if self.other { b"other" } else { b"memory" },
                    b"demo",
                )
                .unwrap(),
                length: self.data.as_ref().map(|v| v.len() as u64),
                archive: self.archive.clone(),
                sealed: self.sealed,
                exclusive: true,
                readable: true,
                truncatable: true,
                atomic_checkpoints: true,
                exact_u64: !self.imprecise,
                durability: CheckpointDurability::Flush,
            })
        })
    }
    fn create(&mut self) -> StoreFuture<'_, ()> {
        Box::pin(async move {
            self.event("create", 0)?;
            if self.data.is_some() || self.revision != 1 {
                return Err(StoreError::Conflict);
            }
            self.data = Some(vec![]);
            Ok(())
        })
    }
    fn read_at<'a>(&'a mut self, pos: u64, out: &'a mut [u8]) -> StoreFuture<'a, usize> {
        Box::pin(async move {
            self.event("read", pos)?;
            self.revoked = self.revoke_after_read;
            if let Some(handle) = &self.observe {
                assert_eq!(handle.metrics().downloads().peak_buffered_bytes(), 0);
                assert_eq!(handle.progress()[0].downloaded_bytes(), 0);
                handle
                    .set_download_window(DownloadWindow::new(3, 64 << 20))
                    .unwrap();
            }
            let bytes = &self.data.as_ref().unwrap()[pos as usize..];
            let n = bytes
                .len()
                .min(out.len())
                .min(self.chunk.unwrap_or(usize::MAX));
            out[..n].copy_from_slice(&bytes[..n]);
            Ok(n)
        })
    }
    fn truncate(&mut self, pos: u64) -> StoreFuture<'_, ()> {
        Box::pin(async move {
            self.event("truncate", pos)?;
            let data = self.data.as_mut().unwrap();
            if self.sealed || data.len() as u64 <= pos {
                return Err(StoreError::Conflict);
            }
            data.truncate(pos as usize);
            self.event("truncated", pos)
        })
    }
    fn append<'a>(&'a mut self, pos: u64, bytes: &'a [u8]) -> StoreFuture<'a, usize> {
        Box::pin(async move {
            self.event("append", pos)?;
            if self.stall {
                std::future::pending::<()>().await;
            }
            let data = self.data.as_mut().unwrap();
            if self.sealed || data.len() as u64 != pos {
                return Err(StoreError::Conflict);
            }
            let n = bytes.len().min(self.chunk.unwrap_or(usize::MAX));
            data.extend_from_slice(&bytes[..n]);
            self.event("appended", pos + n as u64)?;
            Ok(n)
        })
    }
    fn persist(&mut self, n: u64, _: CheckpointDurability) -> StoreFuture<'_, ()> {
        Box::pin(async move {
            self.event("persist", n)?;
            assert_eq!(self.data.as_ref().unwrap().len() as u64, n);
            self.persisted = n;
            Ok(())
        })
    }
    fn commit_checkpoint<'a>(
        &'a mut self,
        expected: u64,
        cp: &'a PortableCheckpoint,
    ) -> StoreFuture<'a, ()> {
        Box::pin(async move {
            self.event("commit", cp.bytes_written())?;
            if expected != self.revision || cp.revision() != expected + 1 {
                return Err(StoreError::Conflict);
            }
            assert_eq!(self.persisted, cp.bytes_written());
            assert_eq!(self.sealed, cp.is_completed());
            let bytes = cp.to_bytes();
            self.largest = self.largest.max(bytes.len());
            self.archive = Some(bytes);
            self.revision += 1;
            self.event("committed", cp.bytes_written())
        })
    }
    fn seal<'a>(&'a mut self, cp: &'a PortableCheckpoint) -> StoreFuture<'a, ()> {
        Box::pin(async move {
            self.event("seal", cp.bytes_written())?;
            assert!(cp.is_finalizing());
            assert_eq!(cp.bytes_written(), self.data.as_ref().unwrap().len() as u64);
            assert_eq!(
                cp.prefix_sha256()[..],
                Sha256::digest(self.data.as_ref().unwrap())[..]
            );
            self.sealed = true;
            self.event("sealed", cp.bytes_written())
        })
    }
}
#[cfg(not(target_arch = "wasm32"))]
#[tokio::main(flavor = "current_thread")]
async fn main() {
    if std::env::args().nth(1).as_deref() == Some("--digests") {
        for name in ["video", "embedded", "fmp4", "audio", "external", "aes"] {
            let fixture = profile(name);
            let mut store = MemoryStore {
                fault: Some(("commit", 2)),
                ..Default::default()
            };
            store.run(&fixture).await.unwrap_err();
            store.run(&fixture).await.unwrap();
            let bytes = store.data.unwrap();
            println!("{name} {} {:x}", bytes.len(), Sha256::digest(&bytes));
        }
        return;
    }
    let fixture = Fixture::default();
    let mut store = MemoryStore {
        fault: Some(("committed", 3)),
        ..Default::default()
    };
    let err = store.run(&fixture).await.unwrap_err();
    println!(
        "interruption {:?}, confirmed prefix {}",
        err.store_error(),
        store.checkpoint().bytes_written()
    );
    let report = store.run(&fixture).await.unwrap();
    println!("{}", store.log.join("\n"));
    let (expected, _) = fixture
        .session(None, options(), "v1", true)
        .unwrap()
        .into_bytes(2 << 20, OutputFormat::FragmentedMp4)
        .await
        .unwrap();
    assert_eq!(store.data.as_ref().unwrap(), &expected);
    println!(
        "{} bytes, largest archive {} bytes",
        report.media().bytes_written(),
        store.largest
    );
    let start = std::time::Instant::now();
    store.run(&fixture).await.unwrap();
    println!("offline verification {:?}", start.elapsed());
}
#[cfg(target_arch = "wasm32")]
fn main() {}
