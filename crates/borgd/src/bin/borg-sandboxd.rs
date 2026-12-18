//! `borg-sandboxd`: the server a hosted Borg's sandbox runs. See
//! `borgd::sandbox_server`.

use anyhow::Result;
use borgd::sandbox_server::{
    self, Sandbox, ADDR_ENV, DEFAULT_ADDR, DEFAULT_PREVIEW_ADDR, PREVIEW_ADDR_ENV,
};

fn main() -> Result<()> {
    if std::env::args().nth(1).as_deref() == Some("--version") {
        println!("borg-sandboxd {}", env!("CARGO_PKG_VERSION"));
        return Ok(());
    }
    // The tools keep their own bookkeeping under a Borg home. A sandbox has
    // none worth keeping, so it gets a throwaway one beside its temp files,
    // whatever home the image it runs from names: that one is the Borg's,
    // and is not there to write to.
    std::env::set_var("BORG_HOME", std::env::temp_dir().join("borg-sandbox-home"));
    tracing_subscriber::fmt()
        .with_writer(std::io::stderr)
        .init();

    let sandbox = Sandbox::from_env()?;
    let addr = std::env::var(ADDR_ENV).unwrap_or_else(|_| DEFAULT_ADDR.to_owned());
    let preview_addr =
        std::env::var(PREVIEW_ADDR_ENV).unwrap_or_else(|_| DEFAULT_PREVIEW_ADDR.to_owned());
    tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()?
        .block_on(sandbox_server::serve(sandbox, &addr, &preview_addr))
}
