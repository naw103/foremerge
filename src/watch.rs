//! `foremerge watch`: the `status` screen, redrawn every few seconds, read
//! without writing to the ledger.
//!
//! Every frame opens the ledger read-only, reads one `status` snapshot in a
//! single read transaction, and closes the connection before it waits for the
//! next one, so nothing is held open between frames and a writer never waits
//! on the view. The screen is redrawn with two plain ANSI sequences, and only
//! when standard output is a terminal: piped output gets one frame after
//! another, and `--once` prints a single frame for tests and scripts.

use crate::model::StatusReport;
use anyhow::Result;
use chrono::{DateTime, Utc};
use serde_json::json;
use std::io::{self, IsTerminal, Write};
use std::time::Duration;

/// Seconds between frames unless `--interval` says otherwise.
pub const DEFAULT_INTERVAL_SECONDS: u64 = 2;

/// Move the cursor home and clear the screen.
const CLEAR_SCREEN: &str = "\x1b[H\x1b[2J";

/// How `watch` runs.
#[derive(Debug, Clone, Copy)]
pub(crate) struct Options {
    pub interval: Duration,
    /// Print one frame and exit.
    pub once: bool,
    /// One JSON envelope per frame, one per line, instead of the screen.
    pub json: bool,
}

/// Show frames until Ctrl-C, or one frame with `once`.
///
/// `read` takes one snapshot. A failure on the first frame is returned, so a
/// ledger that cannot be watched at all fails the command. A failure after
/// that, such as a moment of lock contention, is shown in its frame and the
/// view keeps going.
pub(crate) async fn run(
    options: Options,
    mut read: impl FnMut() -> Result<StatusReport>,
    render: impl Fn(&StatusReport) -> String,
    error_code: impl Fn(&anyhow::Error) -> String,
) -> Result<()> {
    // Registered before the first frame, so a Ctrl-C at any point after the
    // first frame appears ends the loop instead of killing the process.
    let mut interrupt = if options.once {
        None
    } else {
        Some(Interrupt::new()?)
    };
    let redraw = !options.once && !options.json && io::stdout().is_terminal();
    let mut first = true;
    loop {
        let outcome = read();
        if first && outcome.is_err() {
            return outcome.map(|_| ());
        }
        let frame = compose(&outcome, &options, Utc::now(), &render, &error_code);
        let mut text = String::new();
        if redraw {
            text.push_str(CLEAR_SCREEN);
        } else if !first && !options.json {
            text.push('\n');
        }
        text.push_str(&frame);
        text.push('\n');
        write_stdout(&text)?;
        first = false;
        let Some(interrupt) = interrupt.as_mut() else {
            return Ok(());
        };
        tokio::select! {
            () = interrupt.recv() => {
                if redraw {
                    // Leave the shell prompt on a line of its own.
                    write_stdout("\n")?;
                }
                return Ok(());
            }
            () = tokio::time::sleep(options.interval) => {}
        }
    }
}

fn write_stdout(text: &str) -> Result<()> {
    let stdout = io::stdout();
    let mut stdout = stdout.lock();
    stdout.write_all(text.as_bytes())?;
    stdout.flush()?;
    Ok(())
}

/// One frame, without the trailing newline or any screen control.
fn compose(
    outcome: &Result<StatusReport>,
    options: &Options,
    read_at: DateTime<Utc>,
    render: impl Fn(&StatusReport) -> String,
    error_code: impl Fn(&anyhow::Error) -> String,
) -> String {
    if options.json {
        let envelope = match outcome {
            Ok(report) => json!({ "ok": true, "data": report }),
            Err(error) => json!({
                "ok": false,
                "error": { "code": error_code(error), "message": format!("{error:#}") }
            }),
        };
        return envelope.to_string();
    }
    let clock = read_at.format("%H:%M:%S");
    let every = if options.once {
        String::new()
    } else {
        format!(
            " Refreshes every {}s; Ctrl-C exits.",
            options.interval.as_secs()
        )
    };
    match outcome {
        Ok(report) => format!(
            "Foremerge watch: ledger event {}, read at {clock} UTC.{every}\n\n{}",
            report.as_of_event,
            render(report).trim_end()
        ),
        Err(error) => format!(
            "Foremerge watch: the ledger could not be read at {clock} UTC; trying again.{every}\n\nerror: {error:#}"
        ),
    }
}

/// Ctrl-C, listened for from the moment it is created.
#[cfg(unix)]
struct Interrupt(tokio::signal::unix::Signal);

#[cfg(unix)]
impl Interrupt {
    fn new() -> Result<Self> {
        use tokio::signal::unix::{SignalKind, signal};
        Ok(Self(signal(SignalKind::interrupt())?))
    }

    async fn recv(&mut self) {
        self.0.recv().await;
    }
}

#[cfg(windows)]
struct Interrupt(tokio::signal::windows::CtrlC);

#[cfg(windows)]
impl Interrupt {
    fn new() -> Result<Self> {
        Ok(Self(tokio::signal::windows::ctrl_c()?))
    }

    async fn recv(&mut self) {
        self.0.recv().await;
    }
}

#[cfg(not(any(unix, windows)))]
struct Interrupt;

#[cfg(not(any(unix, windows)))]
impl Interrupt {
    fn new() -> Result<Self> {
        Ok(Self)
    }

    async fn recv(&mut self) {
        std::future::pending::<()>().await;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{Foremerge, Store};

    fn report() -> StatusReport {
        Foremerge::new(Store::in_memory().unwrap())
            .status()
            .unwrap()
    }

    fn noon() -> DateTime<Utc> {
        DateTime::parse_from_rfc3339("2026-12-05T12:00:05Z")
            .unwrap()
            .with_timezone(&Utc)
    }

    fn options(once: bool, json: bool) -> Options {
        Options {
            interval: Duration::from_secs(3),
            once,
            json,
        }
    }

    #[test]
    fn a_frame_heads_the_status_screen_with_when_it_was_read() {
        let frame = compose(
            &Ok(report()),
            &options(false, false),
            noon(),
            |_| "Agents (0 active)\n  none\n\n".to_string(),
            |_| "ERROR".to_string(),
        );
        assert_eq!(
            frame,
            "Foremerge watch: ledger event 0, read at 12:00:05 UTC. Refreshes every 3s; Ctrl-C exits.\n\nAgents (0 active)\n  none"
        );
        assert!(!frame.contains('\u{1b}'), "screen control is added by run");
    }

    #[test]
    fn a_single_frame_says_nothing_about_refreshing() {
        let frame = compose(
            &Ok(report()),
            &options(true, false),
            noon(),
            |_| "body".to_string(),
            |_| "ERROR".to_string(),
        );
        assert_eq!(
            frame,
            "Foremerge watch: ledger event 0, read at 12:00:05 UTC.\n\nbody"
        );
    }

    #[test]
    fn a_failed_read_is_shown_and_the_view_keeps_going() {
        let failure: Result<StatusReport> = Err(anyhow::anyhow!("BUSY: database is locked"));
        let frame = compose(
            &failure,
            &options(false, false),
            noon(),
            |_| unreachable!(),
            |_| "BUSY".to_string(),
        );
        assert!(frame.contains("could not be read at 12:00:05 UTC; trying again"));
        assert!(frame.ends_with("error: BUSY: database is locked"));

        let line = compose(
            &failure,
            &options(false, true),
            noon(),
            |_| unreachable!(),
            |_| "BUSY".to_string(),
        );
        let value: serde_json::Value = serde_json::from_str(&line).unwrap();
        assert_eq!(value["ok"], false);
        assert_eq!(value["error"]["code"], "BUSY");
    }

    #[test]
    fn a_json_frame_is_the_status_envelope_on_one_line() {
        let line = compose(
            &Ok(report()),
            &options(true, true),
            noon(),
            |_| unreachable!(),
            |_| "ERROR".to_string(),
        );
        assert!(!line.contains('\n'));
        let value: serde_json::Value = serde_json::from_str(&line).unwrap();
        assert_eq!(value["ok"], true);
        assert_eq!(value["data"]["as_of_event"], 0);
        assert!(value["data"]["agents"].is_array());
    }
}
