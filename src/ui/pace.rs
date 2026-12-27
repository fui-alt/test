//! Frame pacing: no more frames than the screen can show.
//!
//! Vsync holds frames to the refresh rate, unless the graphics driver is set to force it
//! off (NVIDIA's "Vertical sync: Off"): then every input event is a frame, ~1000 fps
//! with a 1000 Hz mouse (issue #71).

use std::sync::{Mutex, OnceLock};
use std::time::{Duration, Instant};

static STATE: Mutex<Option<Pace>> = Mutex::new(None);

struct Pace {
    last: Instant,
    gap: Option<Duration>,
    gap_checked: Instant,
    was_hidden: bool,
    window: Instant,
    frames: u32,
    worst: Duration,
}

/// Waits out the rest of the gap since the last frame. The gap is a little under one
/// refresh, so a working vsync sets the pace and this never waits. Only where the app
/// can ask the refresh rate (Windows); elsewhere a guess could hold back a faster screen.
///
/// eframe has no hook after a frame is shown, so the wait comes after input is read:
/// input that arrives meanwhile shows a frame later, about what vsync costs anyway.
///
/// Dev hooks: YTM_FPS=<hz> holds each frame to exactly 1/<hz> s instead, as vsync does
/// on a visible window of that refresh rate (test windows sit off-screen, where Windows
/// gives them ~21 fps); YTM_FPS_LOG logs the rate reached every 5 s.
pub(super) fn frame(ctx: &egui::Context, hidden: bool) {
    // A second pass in the same frame is no new frame.
    if ctx.current_pass_index() > 0 {
        return;
    }
    static DEV_HZ: OnceLock<Option<f64>> = OnceLock::new();
    let dev_hz = *DEV_HZ.get_or_init(|| std::env::var("YTM_FPS").ok().and_then(|v| v.parse().ok()));
    let gap = || match dev_hz {
        Some(hz) => Some(Duration::from_secs_f64(1.0 / hz)),
        None => crate::fullscreen::refresh_rate().map(|hz| Duration::from_secs_f64(0.9 / hz)),
    };
    let mut st = STATE.lock().unwrap();
    let now = Instant::now();
    let p = st.get_or_insert_with(|| Pace {
        last: now,
        // No monitor query for an app launched directly into the tray. Keep a
        // conservative cap until its first visible frame (unless testing a rate).
        gap: if hidden && dev_hz.is_none() { Some(Duration::from_millis(15)) } else { gap() },
        gap_checked: now, was_hidden: hidden, window: now, frames: 0, worst: Duration::ZERO,
    });
    // The window may have moved to a screen with another refresh rate. While
    // hidden, retain the last cap without querying display settings every second.
    // Refresh immediately when shown again, even within the same second.
    if refresh_due(hidden, p.was_hidden, now - p.gap_checked) {
        p.gap = gap();
        p.gap_checked = now;
    }
    p.was_hidden = hidden;
    if let Some(next) = p.gap.map(|g| p.last + g)
        && next > now
    {
        std::thread::sleep(next - now);
    }
    let start = Instant::now();
    p.worst = p.worst.max(start - p.last);
    p.last = start;
    p.frames += 1;
    let span = p.last.duration_since(p.window).as_secs_f64();
    if span >= 5.0 {
        if std::env::var_os("YTM_FPS_LOG").is_some() {
            log::info!("fps {:.1}, longest frame {} ms", p.frames as f64 / span, p.worst.as_millis());
        }
        p.window = p.last;
        p.frames = 0;
        p.worst = Duration::ZERO;
    }
}

fn refresh_due(hidden: bool, was_hidden: bool, elapsed: Duration) -> bool {
    !hidden && (was_hidden || elapsed >= Duration::from_secs(1))
}

/// Asks for the next frame `gap` after this one began. A delay given to egui counts from
/// the moment it's asked, partway through the frame, so a whole frame's work and the
/// drawing would add to it and miss the screen's refresh.
pub(super) fn repaint_after(ctx: &egui::Context, gap: Duration) {
    let began = STATE.lock().unwrap().as_ref().map_or_else(Instant::now, |p| p.last);
    ctx.request_repaint_after(gap.saturating_sub(began.elapsed()));
}


#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn monitor_refresh_suspends_while_hidden_and_resumes_on_show() {
        assert!(!refresh_due(true, false, Duration::from_secs(1)));
        assert!(!refresh_due(true, true, Duration::from_secs(3600)));
        assert!(refresh_due(false, true, Duration::ZERO));
        assert!(!refresh_due(false, false, Duration::from_millis(999)));
        assert!(refresh_due(false, false, Duration::from_secs(1)));
    }
}
