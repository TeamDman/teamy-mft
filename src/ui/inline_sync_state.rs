use super::DriveSyncRow;
use crate::sync::SyncDrivePhase;
use crate::sync::SyncProgressEvent;
use crate::windows_utils::system::SystemMemoryStatus;
use ratatui::Frame;
use ratatui::layout::Constraint;
use ratatui::layout::Direction;
use ratatui::layout::Layout;
use ratatui::style::Color;
use ratatui::style::Modifier;
use ratatui::style::Style;
use ratatui::text::Line;
use ratatui::text::Span;
use ratatui::widgets::LineGauge;
use ratatui::widgets::Paragraph;
use std::time::Duration;

const SPINNER_FRAMES: [char; 10] = ['⠋', '⠙', '⠹', '⠸', '⠼', '⠴', '⠦', '⠧', '⠇', '⠏'];

/// Pure, deterministic state reduced from [`SyncProgressEvent`] for inline Ratatui rendering.
#[derive(Debug, Clone)]
pub struct InlineSyncState {
    pub via_daemon: bool,
    pub drives: Vec<DriveSyncRow>,
    pub parallelism_label: String,
    pub ram_budget_bytes: u64,
    pub ram_used_bytes: u64,
    pub ram_total_bytes: u64,
    pub ram_available_bytes: u64,
    pub cpu_percent: Option<f64>,
    pub in_flight_index_builds: u32,
    pub reserved_index_ram_bytes: u64,
    pub elapsed: Duration,
    pub cancelling: bool,
    pub spinner_tick: u64,
}

impl InlineSyncState {
    #[must_use]
    pub fn new(via_daemon: bool, initial_memory: Option<SystemMemoryStatus>) -> Self {
        let (ram_used_bytes, ram_total_bytes, ram_available_bytes) =
            initial_memory.map_or((0, 0, 0), |memory| {
                (
                    memory.used_physical_bytes(),
                    memory.total_physical_bytes,
                    memory.available_physical_bytes,
                )
            });
        Self {
            via_daemon,
            drives: Vec::new(),
            parallelism_label: String::from("planning..."),
            ram_budget_bytes: 0,
            ram_used_bytes,
            ram_total_bytes,
            ram_available_bytes,
            cpu_percent: None,
            in_flight_index_builds: 0,
            reserved_index_ram_bytes: 0,
            elapsed: Duration::ZERO,
            cancelling: false,
            spinner_tick: 0,
        }
    }

    pub fn update_local_metrics(
        &mut self,
        memory: Option<SystemMemoryStatus>,
        cpu_percent: Option<f64>,
    ) {
        if let Some(memory) = memory {
            self.ram_used_bytes = memory.used_physical_bytes();
            self.ram_total_bytes = memory.total_physical_bytes;
            self.ram_available_bytes = memory.available_physical_bytes;
        }
        if let Some(cpu_percent) = cpu_percent {
            self.cpu_percent = Some(cpu_percent);
        }
    }

    pub fn apply_event(&mut self, event: SyncProgressEvent) {
        match event {
            SyncProgressEvent::PlanReady {
                drives,
                parallelism_label,
                ram_budget_bytes,
            } => {
                self.drives = drives.iter().map(DriveSyncRow::from_planned).collect();
                self.parallelism_label = parallelism_label;
                self.ram_budget_bytes = ram_budget_bytes;
            }
            SyncProgressEvent::DriveProgress {
                drive_letter,
                phase,
                completed,
                total,
                unit,
                detail,
            } => {
                let row = if let Some(existing) = self
                    .drives
                    .iter_mut()
                    .find(|row| row.drive_letter == drive_letter)
                {
                    existing
                } else {
                    self.drives.push(DriveSyncRow::new_discovered(drive_letter));
                    let Some(last) = self.drives.last_mut() else {
                        return;
                    };
                    last
                };
                if phase.is_active() && row.started_at.is_none() {
                    row.started_at = Some(self.elapsed);
                }
                if phase.is_terminal() && row.finished_elapsed.is_none() {
                    let start = row.started_at.unwrap_or(Duration::ZERO);
                    row.finished_elapsed = Some(self.elapsed.saturating_sub(start));
                }
                row.phase = phase;
                row.completed = completed;
                row.total = total;
                row.unit = unit;
                row.detail = detail;
            }
            SyncProgressEvent::SystemMetrics {
                ram_used_bytes,
                ram_total_bytes,
                ram_available_bytes,
                cpu_percent_tenths,
                in_flight_index_builds,
                reserved_index_ram_bytes,
            } => {
                self.ram_used_bytes = ram_used_bytes;
                self.ram_total_bytes = ram_total_bytes;
                self.ram_available_bytes = ram_available_bytes;
                if let Some(tenths) = cpu_percent_tenths {
                    self.cpu_percent = Some(f64::from(tenths) / 10.0);
                }
                self.in_flight_index_builds = in_flight_index_builds;
                self.reserved_index_ram_bytes = reserved_index_ram_bytes;
            }
        }
    }

    #[must_use]
    pub fn completed_drive_count(&self) -> usize {
        self.drives
            .iter()
            .filter(|row| row.phase.is_terminal())
            .count()
    }

    /// Weighted overall completion ratio across all planned drives.
    #[must_use]
    #[expect(
        clippy::cast_precision_loss,
        reason = "progress bar ratio tolerates f64 mantissa precision for weighted drive sizes"
    )]
    pub fn overall_progress_ratio(&self) -> f64 {
        if self.drives.is_empty() {
            return 0.0;
        }
        let mut weighted_done = 0.0f64;
        let mut weighted_total = 0.0f64;
        for row in &self.drives {
            let weight = if row.phase == SyncDrivePhase::Skipped {
                1.0
            } else {
                (row.estimated_mft_bytes.max(64 * 1024 * 1024)) as f64
            };
            weighted_done += weight * row.overall_ratio();
            weighted_total += weight;
        }
        if weighted_total <= 0.0 {
            0.0
        } else {
            (weighted_done / weighted_total).clamp(0.0, 1.0)
        }
    }

    #[must_use]
    #[expect(
        clippy::cast_precision_loss,
        reason = "RAM percentage display rounds to 1 decimal place"
    )]
    fn ram_available_percent(&self) -> f64 {
        if self.ram_total_bytes == 0 {
            return 0.0;
        }
        ((self.ram_available_bytes as f64) / (self.ram_total_bytes as f64) * 100.0)
            .clamp(0.0, 100.0)
    }

    /// Render the compact inline sync dashboard using fixed-width columns so live counters
    /// never shift horizontally.
    #[expect(
        clippy::too_many_lines,
        reason = "renders the compact multi-row inline sync dashboard procedurally in one pass"
    )]
    pub fn render(&self, frame: &mut Frame<'_>) {
        let area = frame.area();
        if area.height == 0 || area.width == 0 {
            return;
        }

        let has_footer = area.height >= 4;
        let chunks = Layout::default()
            .direction(Direction::Vertical)
            .constraints([
                Constraint::Length(1),
                Constraint::Length(u16::from(area.height >= 2)),
                Constraint::Min(0),
                Constraint::Length(u16::from(has_footer)),
            ])
            .split(area);

        // Row 0: Mode + elapsed + drives done + live RAM + live CPU.
        let mode_label = if self.cancelling {
            "Cancelling...   "
        } else if self.via_daemon {
            "Syncing (daemon)"
        } else {
            "Syncing         "
        };
        let mode_color = if self.cancelling {
            Color::Yellow
        } else {
            Color::Cyan
        };
        let elapsed_secs = self.elapsed.as_secs_f64();
        let ram_avail_pct = self.ram_available_percent();
        let ram_color = if ram_avail_pct >= 30.0 {
            Color::Green
        } else if ram_avail_pct >= 15.0 {
            Color::Yellow
        } else {
            Color::Red
        };
        let mut header_spans = vec![
            Span::styled(
                mode_label,
                Style::default().fg(mode_color).add_modifier(Modifier::BOLD),
            ),
            Span::raw(format!(
                " {elapsed_secs:>5.1}s | {:>2}/{:<2} drives",
                self.completed_drive_count(),
                self.drives.len()
            )),
        ];
        if self.ram_total_bytes > 0 {
            header_spans.push(Span::raw(" | RAM "));
            header_spans.push(Span::styled(
                format!(
                    "{}/{} ({:>4.1}% free)",
                    format_bytes(self.ram_used_bytes),
                    format_bytes(self.ram_total_bytes),
                    ram_avail_pct,
                ),
                Style::default().fg(ram_color).add_modifier(Modifier::BOLD),
            ));
        }
        let cpu_text = self
            .cpu_percent
            .map_or_else(|| String::from(" --.-%"), |pct| format!("{pct:>5.1}%"));
        header_spans.push(Span::raw(" | CPU "));
        header_spans.push(Span::styled(
            cpu_text,
            Style::default()
                .fg(Color::Magenta)
                .add_modifier(Modifier::BOLD),
        ));
        frame.render_widget(Paragraph::new(Line::from(header_spans)), chunks[0]);

        // Row 1: Overall progress gauge + parallelism / RAM-budget status.
        if chunks[1].height > 0 {
            let overall = self.overall_progress_ratio();
            let gauge_label = if self.ram_budget_bytes > 0 {
                format!(
                    "{:>5.1}% | {} (budget {}, {} idx / {}) ",
                    overall * 100.0,
                    self.parallelism_label,
                    format_bytes(self.ram_budget_bytes),
                    self.in_flight_index_builds,
                    format_bytes(self.reserved_index_ram_bytes),
                )
            } else {
                format!("{:>5.1}% | {} ", overall * 100.0, self.parallelism_label)
            };
            let gauge = LineGauge::default()
                .ratio(overall)
                .label(gauge_label)
                .filled_style(Style::default().fg(Color::Cyan))
                .unfilled_style(Style::default().fg(Color::DarkGray));
            frame.render_widget(gauge, chunks[1]);
        }

        // Middle rows: Per-drive phase, mini bar, percentage, counts, and sub-step detail.
        let body_rows = usize::from(chunks[2].height);
        if body_rows > 0 {
            let mut ordered: Vec<&DriveSyncRow> = self.drives.iter().collect();
            ordered.sort_by_key(|row| (row.display_priority(), row.drive_letter));

            let bar_width = if area.width >= 96 {
                18usize
            } else if area.width >= 72 {
                12usize
            } else {
                0usize
            };

            let visible_count = if ordered.len() > body_rows && body_rows > 1 {
                body_rows - 1
            } else {
                body_rows
            };
            let mut lines = Vec::with_capacity(body_rows);
            for row in ordered.iter().take(visible_count) {
                lines.push(self.render_drive_row(row, bar_width));
            }
            if ordered.len() > visible_count && body_rows > 1 {
                let hidden = &ordered[visible_count..];
                let hidden_queued = hidden
                    .iter()
                    .filter(|row| row.phase == SyncDrivePhase::Queued)
                    .count();
                let hidden_done = hidden.iter().filter(|row| row.phase.is_terminal()).count();
                lines.push(Line::from(Span::styled(
                    format!(
                        " ... +{} more drives ({hidden_queued} queued, {hidden_done} finished)",
                        hidden.len()
                    ),
                    Style::default().fg(Color::DarkGray),
                )));
            }
            if lines.is_empty() {
                let spinner = SPINNER_FRAMES[usize::try_from(
                    self.spinner_tick % (SPINNER_FRAMES.len() as u64),
                )
                .unwrap_or(0)];
                lines.push(Line::from(Span::styled(
                    format!(" {spinner} Preparing drives and preflight checks..."),
                    Style::default().fg(Color::DarkGray),
                )));
            }
            frame.render_widget(Paragraph::new(lines), chunks[2]);
        }

        // Footer row.
        if chunks[3].height > 0 {
            let footer = if self.cancelling {
                Line::from(Span::styled(
                    "Cancelling... waiting for active drive workers to drain cleanly",
                    Style::default()
                        .fg(Color::Yellow)
                        .add_modifier(Modifier::BOLD),
                ))
            } else {
                Line::from(Span::styled(
                    "Ctrl+C / q: cancel",
                    Style::default().fg(Color::DarkGray),
                ))
            };
            frame.render_widget(Paragraph::new(footer), chunks[3]);
        }
    }

    fn render_drive_row(&self, row: &DriveSyncRow, bar_width: usize) -> Line<'static> {
        let phase_color = match row.phase {
            SyncDrivePhase::ReadingMft
            | SyncDrivePhase::FlushingMft
            | SyncDrivePhase::LoadingMft => Color::Cyan,
            SyncDrivePhase::ApplyingFixups
            | SyncDrivePhase::CollectingRecords
            | SyncDrivePhase::ResolvingPaths
            | SyncDrivePhase::EncodingState
            | SyncDrivePhase::BuildingSearchIndex
            | SyncDrivePhase::WritingSearchIndex
            | SyncDrivePhase::PublishingSidecars => Color::Yellow,
            SyncDrivePhase::ReplayingUsn => Color::Magenta,
            SyncDrivePhase::Completed => Color::Green,
            SyncDrivePhase::Queued | SyncDrivePhase::Skipped => Color::DarkGray,
            SyncDrivePhase::Failed => Color::Red,
        };

        let mut spans = vec![
            Span::styled(
                format!(" {}: ", row.drive_letter),
                Style::default().add_modifier(Modifier::BOLD),
            ),
            Span::styled(
                format!("{:<15} ", row.phase.label()),
                Style::default().fg(phase_color),
            ),
        ];

        let determinate =
            row.total > 0 || row.phase.is_terminal() || row.phase == SyncDrivePhase::Queued;
        if bar_width > 0 {
            let (filled_str, unfilled_str) = if determinate {
                render_bar_parts(row.phase_ratio(), bar_width)
            } else {
                render_indeterminate_bar(self.spinner_tick, bar_width)
            };
            spans.push(Span::styled("[", Style::default().fg(Color::DarkGray)));
            spans.push(Span::styled(filled_str, Style::default().fg(phase_color)));
            spans.push(Span::styled(
                unfilled_str,
                Style::default().fg(Color::DarkGray),
            ));
            spans.push(Span::styled("] ", Style::default().fg(Color::DarkGray)));
        }

        if determinate {
            spans.push(Span::raw(format!("{:>5.1}% ", row.phase_ratio() * 100.0)));
        } else {
            let spinner = SPINNER_FRAMES
                [usize::try_from(self.spinner_tick % (SPINNER_FRAMES.len() as u64)).unwrap_or(0)];
            spans.push(Span::styled(
                format!("   {spinner}   "),
                Style::default().fg(phase_color),
            ));
        }

        let metric = format_row_metric(row);
        if !metric.is_empty() {
            spans.push(Span::raw(metric));
        }
        if let Some(detail) = &row.detail {
            spans.push(Span::styled(
                format!("  ({detail})"),
                Style::default().fg(Color::DarkGray),
            ));
        }

        Line::from(spans)
    }
}

#[expect(
    clippy::cast_possible_truncation,
    clippy::cast_sign_loss,
    clippy::cast_precision_loss,
    reason = "progress bar cell count is bounded by small terminal width"
)]
fn render_bar_parts(ratio: f64, width: usize) -> (String, String) {
    let filled = ((ratio.clamp(0.0, 1.0) * (width as f64)).round() as usize).min(width);
    let unfilled = width.saturating_sub(filled);
    ("█".repeat(filled), "░".repeat(unfilled))
}

fn render_indeterminate_bar(tick: u64, width: usize) -> (String, String) {
    if width == 0 {
        return (String::new(), String::new());
    }
    let pulse = width.min(3);
    let pos = usize::try_from(tick % (width as u64)).unwrap_or(0);
    let mut bar = String::with_capacity(width * 3);
    for idx in 0..width {
        let in_pulse = (idx >= pos && idx < pos + pulse)
            || (pos + pulse > width && idx < (pos + pulse) - width);
        bar.push(if in_pulse { '▓' } else { '░' });
    }
    (bar, String::new())
}

fn format_row_metric(row: &DriveSyncRow) -> String {
    if row.phase == SyncDrivePhase::Completed {
        if let Some(elapsed) = row.finished_elapsed {
            return format!("{:.1}s", elapsed.as_secs_f64());
        }
        return String::new();
    }
    if row.phase == SyncDrivePhase::Queued && row.estimated_mft_bytes > 0 {
        return format!("{} MFT", format_bytes(row.estimated_mft_bytes));
    }
    if row.total > 0 {
        if row.unit == "bytes" {
            return format!(
                "{:>9} / {:<9}",
                format_bytes(row.completed),
                format_bytes(row.total)
            );
        }
        if !row.unit.is_empty() {
            return format!(
                "{:>6} / {:<6} {}",
                format_count(row.completed),
                format_count(row.total),
                row.unit
            );
        }
    }
    String::new()
}

/// Format bytes using binary IEC units (`B`, `KiB`, `MiB`, `GiB`, `TiB`).
#[must_use]
#[expect(
    clippy::cast_precision_loss,
    reason = "human-readable IEC byte display rounds to 1-2 decimal places"
)]
pub fn format_bytes(bytes: u64) -> String {
    const KIB: f64 = 1024.0;
    const MIB: f64 = KIB * 1024.0;
    const GIB: f64 = MIB * 1024.0;
    const TIB: f64 = GIB * 1024.0;

    let value = bytes as f64;
    if value >= TIB {
        format!("{:.2} TiB", value / TIB)
    } else if value >= GIB {
        format!("{:.2} GiB", value / GIB)
    } else if value >= MIB {
        format!("{:.1} MiB", value / MIB)
    } else if value >= KIB {
        format!("{:.1} KiB", value / KIB)
    } else {
        format!("{bytes} B")
    }
}

/// Format an integer count compactly (`12,345` or `1.2M`).
#[must_use]
#[expect(
    clippy::cast_precision_loss,
    reason = "human-readable compact count display rounds to 1 decimal place"
)]
pub fn format_count(count: u64) -> String {
    if count >= 1_000_000 {
        format!("{:.2}M", (count as f64) / 1_000_000.0)
    } else if count >= 10_000 {
        format!("{:.1}k", (count as f64) / 1_000.0)
    } else {
        count.to_string()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::domain::DriveLetter;
    use crate::sync::SyncPlannedDrive;
    use ratatui::Terminal;
    use ratatui::TerminalOptions;
    use ratatui::Viewport;
    use ratatui::backend::TestBackend;

    const GIB: u64 = 1024 * 1024 * 1024;

    #[test]
    fn renders_cleanly_at_wide_medium_and_tiny_sizes_on_test_backend() {
        let mut state = InlineSyncState::new(
            true,
            Some(SystemMemoryStatus {
                total_physical_bytes: 64 * GIB,
                available_physical_bytes: 28 * GIB,
            }),
        );
        state.apply_event(SyncProgressEvent::PlanReady {
            drives: vec![
                SyncPlannedDrive {
                    drive_letter: DriveLetter::G,
                    estimated_mft_bytes: 3 * GIB,
                    estimated_index_ram_bytes: 18 * GIB,
                    skipped: false,
                },
                SyncPlannedDrive {
                    drive_letter: DriveLetter::C,
                    estimated_mft_bytes: GIB,
                    estimated_index_ram_bytes: 6 * GIB,
                    skipped: false,
                },
                SyncPlannedDrive {
                    drive_letter: DriveLetter::F,
                    estimated_mft_bytes: 256 * 1024 * 1024,
                    estimated_index_ram_bytes: 1536 * 1024 * 1024,
                    skipped: false,
                },
            ],
            parallelism_label: String::from("adaptive"),
            ram_budget_bytes: 34 * GIB,
        });
        state.apply_event(SyncProgressEvent::DriveProgress {
            drive_letter: DriveLetter::G,
            phase: SyncDrivePhase::BuildingSearchIndex,
            completed: 2_000_000,
            total: 3_740_000,
            unit: String::from("rows"),
            detail: Some(String::from("indexing rows")),
        });
        state.apply_event(SyncProgressEvent::DriveProgress {
            drive_letter: DriveLetter::C,
            phase: SyncDrivePhase::ReadingMft,
            completed: 512 * 1024 * 1024,
            total: GIB,
            unit: String::from("bytes"),
            detail: None,
        });
        state.apply_event(SyncProgressEvent::DriveProgress {
            drive_letter: DriveLetter::F,
            phase: SyncDrivePhase::Completed,
            completed: 258_000,
            total: 258_000,
            unit: String::from("rows"),
            detail: None,
        });
        state.apply_event(SyncProgressEvent::SystemMetrics {
            ram_used_bytes: 36 * GIB,
            ram_total_bytes: 64 * GIB,
            ram_available_bytes: 28 * GIB,
            cpu_percent_tenths: Some(745),
            in_flight_index_builds: 1,
            reserved_index_ram_bytes: 18 * GIB,
        });
        state.elapsed = Duration::from_millis(8_400);

        for (width, height) in [(120, 8), (80, 6), (48, 4), (24, 2)] {
            let mut terminal = Terminal::with_options(
                TestBackend::new(width, height),
                TerminalOptions {
                    viewport: Viewport::Inline(height),
                },
            )
            .unwrap();
            terminal.draw(|frame| state.render(frame)).unwrap();
        }

        let mut terminal = Terminal::with_options(
            TestBackend::new(120, 8),
            TerminalOptions {
                viewport: Viewport::Inline(8),
            },
        )
        .unwrap();
        terminal.draw(|frame| state.render(frame)).unwrap();
        let row0: String = (0..120)
            .map(|x| terminal.backend().buffer()[(x, 0)].symbol())
            .collect();
        assert!(row0.contains("Syncing (daemon)"), "{row0}");
        assert!(row0.contains("RAM"), "{row0}");
        assert!(row0.contains("CPU"), "{row0}");
        assert!(row0.contains("74.5%"), "{row0}");

        let row2: String = (0..120)
            .map(|x| terminal.backend().buffer()[(x, 2)].symbol())
            .collect();
        assert!(row2.contains("C:") || row2.contains("G:"), "{row2}");
    }
}
