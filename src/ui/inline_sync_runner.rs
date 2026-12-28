use super::InlineSyncState;
use crate::sync::SyncProgressEvent;
use crate::sync::SyncProgressReporter;
use crate::terminal::InlineTerminal;
use crate::terminal::TerminalLoggingHandle;
use crate::windows_utils::system::SystemCpuSampler;
use crate::windows_utils::system::SystemMemoryStatus;
use crossterm::event::Event;
use crossterm::event::KeyCode;
use crossterm::event::KeyEventKind;
use crossterm::event::KeyModifiers;
use crossterm::event::{self};
use std::io::BufWriter;
use std::io::IsTerminal;
use std::io::{self};
use std::time::Duration;
use std::time::Instant;
use teamy_cancellation::CancellationScope;
use tokio::sync::mpsc;
use tokio::time::MissedTickBehavior;

const UI_TICK_INTERVAL: Duration = Duration::from_millis(60);
const LOCAL_METRICS_POLL_INTERVAL: Duration = Duration::from_millis(300);
const MIN_INLINE_VIEWPORT_HEIGHT: u16 = 5;
const MAX_INLINE_VIEWPORT_HEIGHT: u16 = 12;

/// Run a sync future with an inline Ratatui progress viewport on `stderr` (with ANSI-styled
/// tracing scrollback flushed cleanly above it) when running interactively and `!no_ui`;
/// otherwise execute directly with plain tracing output.
///
/// # Errors
///
/// Returns an error if the sync future fails or terminal restoration fails.
#[expect(
    clippy::too_many_lines,
    reason = "keeps inline terminal ownership, log flushing, progress reduction, and guaranteed teardown in one visible lifecycle"
)]
pub async fn run_sync_with_inline_ui<T, F, Fut>(
    no_ui: bool,
    via_daemon: bool,
    expected_drive_count: usize,
    terminal_logging: &TerminalLoggingHandle,
    cancellation: &CancellationScope,
    run_worker: F,
) -> eyre::Result<T>
where
    T: Send + 'static,
    F: FnOnce(SyncProgressReporter, CancellationScope) -> Fut,
    Fut: Future<Output = eyre::Result<T>> + Send + 'static,
{
    let interactive = !no_ui
        && io::stdin().is_terminal()
        && io::stdout().is_terminal()
        && io::stderr().is_terminal();

    if !interactive {
        return run_worker(SyncProgressReporter::noop(), cancellation.clone()).await;
    }

    let initial_memory = SystemMemoryStatus::query().ok();
    let mut cpu_sampler = SystemCpuSampler::new();
    let mut state = InlineSyncState::new(via_daemon, initial_memory);
    let started = Instant::now();
    let mut last_metrics_poll = Instant::now();
    let mut last_remote_metrics = Option::<Instant>::None;

    let desired_height = u16::try_from(expected_drive_count.saturating_add(4))
        .unwrap_or(MAX_INLINE_VIEWPORT_HEIGHT)
        .clamp(MIN_INLINE_VIEWPORT_HEIGHT, MAX_INLINE_VIEWPORT_HEIGHT);
    let terminal_rows = crossterm::terminal::size().map_or(desired_height, |(_, rows)| rows);
    let height = desired_height.min(terminal_rows.max(1));

    // Activate stderr log buffering BEFORE enabling raw mode so no tracing line writes
    // directly over the inline Ratatui viewport.
    terminal_logging.set_active(true);
    let mut terminal = match InlineTerminal::open(BufWriter::new(io::stderr()), height) {
        Ok(terminal) => terminal,
        Err(error) => {
            terminal_logging.set_active(false);
            let _ = terminal_logging.flush_remaining_to_stderr();
            tracing::warn!(
                error = %error,
                "Failed to open inline stderr terminal; falling back to plain logging"
            );
            return run_worker(SyncProgressReporter::noop(), cancellation.clone()).await;
        }
    };

    let (progress_tx, mut progress_rx) = mpsc::unbounded_channel::<SyncProgressEvent>();
    let reporter = SyncProgressReporter::new(move |event| {
        let _ = progress_tx.send(event);
    });
    let worker_future = run_worker(reporter, cancellation.clone());
    let mut worker_handle = tokio::spawn(worker_future);

    let mut ticks = tokio::time::interval(UI_TICK_INTERVAL);
    ticks.set_missed_tick_behavior(MissedTickBehavior::Skip);

    let worker_result: eyre::Result<T> = loop {
        tokio::select! {
            joined = &mut worker_handle => {
                while let Ok(ev) = progress_rx.try_recv() {
                    state.apply_event(ev);
                }
                state.elapsed = started.elapsed();
                break joined
                    .map_err(|err| eyre::eyre!("sync worker task panicked: {err}"))
                    .and_then(|inner| inner);
            }
            _ = ticks.tick() => {
                for _ in 0..32 {
                    match event::poll(Duration::ZERO) {
                        Ok(true) => {
                            if let Ok(Event::Key(key)) = event::read()
                                && key.kind == KeyEventKind::Press
                            {
                                let is_ctrl_c = key.code == KeyCode::Char('c')
                                    && key.modifiers.contains(KeyModifiers::CONTROL);
                                if is_ctrl_c || key.code == KeyCode::Char('q') {
                                    state.cancelling = true;
                                    cancellation.request_cancel("Cancelled from inline UI");
                                }
                            }
                        }
                        Ok(false) | Err(_) => break,
                    }
                }

                while let Ok(ev) = progress_rx.try_recv() {
                    if matches!(ev, SyncProgressEvent::SystemMetrics { .. }) {
                        last_remote_metrics = Some(Instant::now());
                    }
                    state.apply_event(ev);
                }

                let now = Instant::now();
                if now.duration_since(last_metrics_poll) >= LOCAL_METRICS_POLL_INTERVAL {
                    last_metrics_poll = now;
                    let remote_fresh = last_remote_metrics
                        .is_some_and(|at| now.duration_since(at) < Duration::from_secs(1));
                    if !remote_fresh {
                        state.update_local_metrics(
                            SystemMemoryStatus::query().ok(),
                            cpu_sampler.sample_percent(),
                        );
                    }
                }

                state.cancelling |= cancellation.is_cancelled();
                state.elapsed = started.elapsed();
                state.spinner_tick = state.spinner_tick.wrapping_add(1);

                flush_logs_above_viewport(&mut terminal, terminal_logging)?;
                if let Some(active) = terminal.terminal_mut() {
                    active.draw(|frame| state.render(frame))?;
                }
            }
        }
    };

    // Always flush remaining logs, restore raw mode/cursor, and re-enable direct stderr logging
    // before returning the worker result.
    let final_flush = flush_logs_above_viewport(&mut terminal, terminal_logging);
    let restored = terminal.close();
    terminal_logging.set_active(false);
    let post_close_flush = terminal_logging.flush_remaining_to_stderr();

    let output = worker_result?;
    final_flush?;
    restored?;
    post_close_flush?;
    Ok(output)
}

fn flush_logs_above_viewport<W: io::Write>(
    terminal: &mut InlineTerminal<W>,
    terminal_logging: &TerminalLoggingHandle,
) -> io::Result<()> {
    let snapshot = terminal_logging.snapshot(256)?;
    if snapshot.entries.is_empty() {
        return Ok(());
    }
    let last_sequence = snapshot.entries.last().map_or(0, |entry| entry.sequence);
    let records = snapshot
        .entries
        .into_iter()
        .map(|entry| entry.text)
        .collect::<Vec<_>>();
    terminal.print_logs(&records)?;
    terminal_logging.acknowledge(last_sequence)?;
    Ok(())
}
