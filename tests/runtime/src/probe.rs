#[path = "../../support/probe.rs"]
mod shared;

async fn suite() -> String {
    use crate::sample_corpus as sample;
    use hls_engine::{ProbeRequest, ProbeStatus, probe};
    let (mut reports, error) = shared::cases().await;
    for name in ["ts_avc_sample", "fmp4_avc_cenc", "fmp4_hevc_cbcs"] {
        let (input, snapshot) = sample::input(name, "protected");
        let request = ProbeRequest::new(input, snapshot)
            .with_key_session(sample::keys(std::sync::Arc::new(sample::Provider)));
        let report = probe(request).await.unwrap();
        assert_eq!(report.status, ProbeStatus::Complete);
        reports.push(report);
    }
    serde_json::json!({"reports":reports,"error":error}).to_string()
}
#[cfg(not(target_arch = "wasm32"))]
pub fn native_suite() -> String {
    futures::executor::block_on(suite())
}
#[cfg(target_arch = "wasm32")]
#[wasm_bindgen::prelude::wasm_bindgen]
pub async fn probe_suite() -> String {
    suite().await
}
