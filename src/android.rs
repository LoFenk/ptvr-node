//! Blocking entry for the Quest app's dedicated node thread. No JNI video/frame copies.
use super::*;
use jni::{
    JNIEnv,
    objects::{JObject, JString},
    sys::jstring,
};

#[unsafe(no_mangle)]
pub extern "system" fn Java_live_ptvr_Viewer_serve(
    mut env: JNIEnv,
    _this: JObject,
    root: JString,
) -> jstring {
    let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| -> Result<()> {
        let path: String = env.get_string(&root)?.into();
        let cfg = cli::Config {
            init: true,
            test_credit: 1_000_000_000,
            lan: true,
            listen: "/ip4/0.0.0.0/udp/0/quic-v1".into(),
            upload_limit: 1_000_000,
            monthly_limit: 500_000_000_000,
            ..Default::default()
        };
        tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .enable_all()
            .build()?
            .block_on(cli::run(path.into(), cfg))
    }));
    let message = match result {
        Ok(Ok(())) => String::new(),
        Ok(Err(e)) => format!("{e:#}"),
        Err(_) => "Node stopped unexpectedly".into(),
    };
    env.new_string(message)
        .map(JString::into_raw)
        .unwrap_or(std::ptr::null_mut())
}
