//! Deterministic 200-row frame-render + diff latency benchmark for `yunta-tui`.
//!
//! Verifies that full native Ratatui frame composition and buffer diffing across
//! a 200-row workload stay comfortably under the `5 ms` (`5_000 us`) p95 budget
//! at `120x35`, `80x24`, and `60x24`.

use std::time::Instant;

use ratatui::backend::TestBackend;
use ratatui::Terminal;
use surco_tty::{KeyCode, KeyEvent};
use yunta_domain::id::RunId;
use yunta_tui::views::render_frame;
use yunta_tui::{seeded_app, ScreenId, TuiTheme};

/// Number of runs populated in the workload list (`200` rows).
const BENCH_ROW_COUNT: u64 = 200;

/// Number of warmup frames rendered before recording timings.
const WARMUP_FRAMES: usize = 10;

/// Number of measured frames per terminal viewport.
const MEASURED_FRAMES: usize = 200;

/// Maximum permitted p95 frame time in microseconds (`5 ms = 5_000 us`) in release builds.
const P95_BUDGET_US: u128 = 5_000;

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let mut app = seeded_app();
    app.show_all_runs = true;
    let template = app
        .runs
        .first()
        .cloned()
        .ok_or("seeded_app must provide at least one template run")?;
    app.runs.clear();
    for idx in 1..=BENCH_ROW_COUNT {
        let mut run = template.clone();
        run.id = RunId::from_parts(1_700_000_000_000 + idx, u128::from(idx));
        run.workflow = format!("workflow-{idx:03}");
        run.request = Some(format!(
            "Benchmark task #{idx}: verify framing and wide glyph 確認"
        ));
        app.runs.push(run);
    }
    let theme = TuiTheme::plain_unicode();
    let enforce_budget = !cfg!(debug_assertions);

    for (cols, rows) in [(120_u16, 35_u16), (80_u16, 24_u16), (60_u16, 24_u16)] {
        app.screen = ScreenId::Runs;
        let backend = TestBackend::new(cols, rows);
        let mut terminal = Terminal::new(backend)?;

        for _ in 0..WARMUP_FRAMES {
            app.handle_key(KeyEvent::plain(KeyCode::Char('j')), false);
            terminal.draw(|f| render_frame(f, &mut app, &theme))?;
        }

        let mut samples_us = Vec::with_capacity(MEASURED_FRAMES);
        for i in 0..MEASURED_FRAMES {
            if i % 2 == 0 {
                app.handle_key(KeyEvent::plain(KeyCode::Char('j')), false);
            } else {
                app.handle_key(KeyEvent::plain(KeyCode::Char('k')), false);
            }
            let start = Instant::now();
            terminal.draw(|f| render_frame(f, &mut app, &theme))?;
            samples_us.push(start.elapsed().as_micros());
        }

        samples_us.sort_unstable();
        let p50 = samples_us
            .get(samples_us.len() / 2)
            .copied()
            .unwrap_or_default();
        let p95 = samples_us
            .get((samples_us.len() * 95) / 100)
            .copied()
            .unwrap_or_default();
        let max = samples_us.last().copied().unwrap_or_default();
        println!(
            "render_frame {cols}x{rows} ({BENCH_ROW_COUNT} rows, {MEASURED_FRAMES} frames): p50={p50}us p95={p95}us max={max}us"
        );
        if enforce_budget && p95 >= P95_BUDGET_US {
            return Err(format!(
                "p95 frame time {p95}us exceeded budget {P95_BUDGET_US}us at {cols}x{rows}"
            )
            .into());
        }
    }
    Ok(())
}
