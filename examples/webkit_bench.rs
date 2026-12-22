//! Headless throughput probe: drives the real engine worker against the
//! tests/fixtures/bench page and reports the page's own timer/frame counts
//! next to the completed GPU images that reached this (UI-side) thread.
#[allow(dead_code, unused_imports)]
#[path = "../src/backend/mod.rs"]
mod backend;
#[cfg(feature = "backend-blitz")]
#[path = "../src/network.rs"]
mod network;
#[path = "../src/platform/mod.rs"]
mod platform;
#[cfg(feature = "backend-blitz")]
#[path = "../src/sgfx_scene.rs"]
mod sgfx_scene;

use backend::{BrowserViewport, BrowserWorker, LoadState};
use std::thread;
use std::time::{Duration, Instant};

fn run() -> Result<(), String> {
    let url = std::env::args()
        .nth(1)
        .ok_or("supply the bench fixture URL")?;
    let viewport = BrowserViewport {
        width: 1280,
        height: 800,
        scale: 1.0,
    };
    let mut worker = BrowserWorker::new(&url, viewport).map_err(|e| e.to_string())?;
    let deadline = Instant::now() + Duration::from_secs(90);
    let mut phase = String::from("load");
    let mut phase_started = Instant::now();
    let mut frames = 0u32;
    let mut held = None;
    loop {
        if let Some(frame) = worker.poll() {
            frames += 1;
            // Like the UI: the previous image is returned once a newer one is shown.
            held = Some(frame);
        }
        let snapshot = worker.snapshot();
        if let LoadState::Failed(error) = snapshot.load_state {
            return Err(error);
        }
        let title = snapshot.title;
        let (next, partial) = match title.strip_prefix("bench-phase:") {
            Some(rest) => match rest.split_once(' ') {
                Some((name, partial)) => (Some(name.to_owned()), Some(partial)),
                None => (Some(rest.to_owned()), None),
            },
            None => (
                title
                    .starts_with("bench-done:")
                    .then(|| String::from("done")),
                None,
            ),
        };
        if let Some(next) = next.filter(|next| *next != phase) {
            println!(
                "MYRICA_BENCH_PHASE name={phase} ms={} output_frames={frames}",
                phase_started.elapsed().as_millis()
            );
            if let Some(partial) = partial {
                println!("MYRICA_BENCH_PARTIAL {partial}");
            }
            phase = next;
            phase_started = Instant::now();
            frames = 0;
        }
        if let Some(result) = title.strip_prefix("bench-done:") {
            println!("MYRICA_BENCH_RESULT {result}");
            break;
        }
        if title.starts_with("bench-error:") {
            return Err(title);
        }
        if Instant::now() > deadline {
            return Err(format!("timed out in phase {phase}, title {title:?}"));
        }
        thread::sleep(Duration::from_millis(1));
    }
    drop(held);
    worker.shutdown();
    Ok(())
}

fn main() {
    if let Err(error) = run() {
        eprintln!("MYRICA_BENCH_FAIL {error}");
        std::process::exit(1);
    }
}
