//! Admin RPC coverage for `GetAgentImage` / `SetAgentImage` /
//! `ClearAgentImage`.
//!
//! Real failure modes guarded:
//! - a refused upload (an executable, a damaged file) leaks into storage or
//!   comes back as an internal error instead of a plain-words
//!   `invalid_argument` the app can show
//! - the bytes served back are the upload rather than the daemon's own PNG
//! - a refused upload replaces the picture already set
//! - clear does not bring the default back
//!
//! Calls the in-process `AdminSvc` with BORG_HOME at a tempdir, serialized
//! because `Database::open()` re-reads BORG_HOME on every call.

#![allow(clippy::expect_used, clippy::unwrap_used, clippy::await_holding_lock)]

use borgd::grpc::admin::AdminSvc;
use borgd::session::SessionRegistry;
use cortex::db::Database;
use protocols::admin::admin_server::Admin;
use protocols::admin::{AgentImageUpload, Empty};
use std::io::Cursor;
use std::sync::Mutex;
use tonic::{Code, Request};

static SERIAL: Mutex<()> = Mutex::new(());

async fn fresh_admin() -> (AdminSvc, tempfile::TempDir) {
    let tmp = tempfile::tempdir().expect("tempdir");
    // SAFETY: tests in this binary are serialized via SERIAL.
    unsafe {
        std::env::set_var("BORG_HOME", tmp.path());
    }
    let _ = Database::open().await.expect("seed DB open");
    (AdminSvc::new(SessionRegistry::new()), tmp)
}

fn jpeg(width: u32, height: u32) -> Vec<u8> {
    let img = image::RgbImage::from_pixel(width, height, image::Rgb([10, 200, 30]));
    let mut out = Vec::new();
    img.write_to(&mut Cursor::new(&mut out), image::ImageFormat::Jpeg)
        .unwrap();
    out
}

async fn stored(admin: &AdminSvc) -> Vec<u8> {
    Admin::get_agent_image(admin, Request::new(Empty {}))
        .await
        .expect("get")
        .into_inner()
        .png
}

async fn upload(admin: &AdminSvc, data: Vec<u8>) -> Result<Vec<u8>, tonic::Status> {
    Admin::set_agent_image(admin, Request::new(AgentImageUpload { data }))
        .await
        .map(|r| r.into_inner().png)
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_upload_is_stored_as_png_and_clear_restores_the_default() {
    let _g = SERIAL
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let (admin, _tmp) = fresh_admin().await;
    assert!(
        stored(&admin).await.is_empty(),
        "no picture before an upload"
    );

    let returned = upload(&admin, jpeg(30, 20)).await.expect("a JPEG is taken");
    let decoded = image::load_from_memory_with_format(&returned, image::ImageFormat::Png)
        .expect("served as a PNG, not the JPEG that was sent");
    assert_eq!((decoded.width(), decoded.height()), (30, 20));
    assert_eq!(stored(&admin).await, returned, "Get serves what Set stored");

    Admin::clear_agent_image(&admin, Request::new(Empty {}))
        .await
        .expect("clear");
    assert!(
        stored(&admin).await.is_empty(),
        "clear brings the default back"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_refused_upload_says_why_and_keeps_the_current_picture() {
    let _g = SERIAL
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let (admin, _tmp) = fresh_admin().await;
    let current = upload(&admin, jpeg(8, 8)).await.expect("seed picture");

    let mut elf = b"\x7fELF\x02\x01\x01\x00".to_vec();
    elf.resize(8192, 0);
    let truncated = {
        let full = jpeg(64, 64);
        full[..full.len() / 3].to_vec()
    };
    for (what, data, message) in [
        (
            "an ELF binary",
            elf,
            "That file isn't a PNG, JPEG, GIF or WebP image.",
        ),
        (
            "a truncated JPEG",
            truncated,
            "That image couldn't be read. It may be damaged.",
        ),
    ] {
        let status = upload(&admin, data).await.expect_err(what);
        assert_eq!(status.code(), Code::InvalidArgument, "{what}");
        assert_eq!(status.message(), message, "{what}");
    }
    assert_eq!(
        stored(&admin).await,
        current,
        "a refusal leaves the picture alone"
    );
}
