use std::path::Path;

use anyhow::{Context, Result};
use tokio::net::TcpListener;

mod api;
mod judge;
mod problems;
mod toolchain;

#[tokio::main]
async fn main() -> Result<()> {
    let port = match std::env::var("PORT") {
        Ok(value) => value
            .parse::<u16>()
            .with_context(|| format!("PORT không hợp lệ: {value}"))?,
        Err(_) => 3000,
    };

    let catalog = problems::scan(Path::new("problems"));
    for error in &catalog.errors {
        eprintln!("[problems] {error}");
    }
    println!("Đã nạp {} bài tập.", catalog.problems.len());

    let toolchain = toolchain::Toolchain::new("tools")?;
    let background_toolchain = toolchain.clone();
    tokio::spawn(async move {
        if let Err(err) = background_toolchain.initialize().await {
            eprintln!("[zig] Khởi tạo toolchain thất bại: {err:#}");
        }
    });

    let state = api::AppState::new(catalog, toolchain);
    let app = api::router(state);

    // Local judge only: never expose the service on the network.
    let listener = TcpListener::bind(("127.0.0.1", port))
        .await
        .with_context(|| format!("Không bind được 127.0.0.1:{port}"))?;
    println!("Duo Judge đang chạy tại http://127.0.0.1:{port}");

    axum::serve(listener, app)
        .await
        .context("Server dừng do lỗi")?;
    Ok(())
}
