//! When the window's next frame is due, and whether it has to be drawn at all.
//!
//! The UI is immediate-mode: a frame is rebuilt from the state each time, and
//! nothing announces that it changed. Rather than have every widget, timer and
//! backend event remember to ask for a redraw (and leave a stale screen behind
//! whenever one forgets), [`FramePacer`] compares each new frame with the one on
//! screen. A picture that stopped changing is only looked at
//! [`REST_INTERVAL`] apart and not drawn again; the first difference, or any
//! input, brings the loop back to speed. A change nobody thought of therefore
//! shows up one such look later instead of never.

use std::time::{Duration, Instant};

use rift_desktop::gfx::PaintList;

/// The frame interval when neither the display nor the user sets the pace
/// (~60 fps): an animation nobody is interacting with, and a loop whose frames
/// are not reaching the display.
pub(crate) const FRAME_INTERVAL: Duration = Duration::from_millis(16);

/// How often a picture at rest is rebuilt to see whether it changed. This is
/// the longest a backend event waits to be shown, so it stays below what is
/// noticeable; building a frame takes well under a millisecond.
const REST_INTERVAL: Duration = Duration::from_millis(50);

/// How long after the last input frames keep coming at the display's own rate,
/// so scrolling, dragging and hover transitions stay as smooth as it allows.
const INTERACTION: Duration = Duration::from_millis(500);

/// Identical frames in a row before the picture counts as at rest. More than
/// one, because an animation can hold still for a frame at its turning point.
const SETTLED_FRAMES: u32 = 3;

/// A picture at rest is still presented this often. It should never matter; it
/// repairs a window whose contents the system lost without saying so.
const REFRESH_INTERVAL: Duration = Duration::from_secs(1);

/// Paces the redraw loop. Every method takes the current time, so the rules can
/// be tested without a window or a clock.
pub(crate) struct FramePacer {
    /// The last input or other window event.
    last_activity: Instant,
    /// What is on screen; `None` when that is unknown (nothing drawn yet, or the
    /// last attempt failed).
    on_screen: Option<PaintList>,
    presented_at: Instant,
    /// How many frames in a row matched `on_screen`.
    unchanged: u32,
    /// The last frame did not reach the display, which therefore did not pace
    /// the loop either: it has to wait by itself or it spins a whole CPU core.
    unpresented: bool,
    /// The loop asked for the coming redraw. One that nobody asked for is the
    /// system wanting the window repainted.
    asked: bool,
    /// The loop's timer has run since the last redraw; see [`Self::redrawing`].
    timer_ran: bool,
}

impl FramePacer {
    pub(crate) fn new(now: Instant) -> Self {
        Self {
            last_activity: now,
            on_screen: None,
            presented_at: now,
            unchanged: 0,
            unpresented: false,
            asked: false,
            timer_ran: true,
        }
    }

    /// Something happened to the window: draw at full speed again.
    pub(crate) fn wake(&mut self, now: Instant) {
        self.last_activity = now;
    }

    /// The loop is asking the system for a redraw.
    pub(crate) fn asking(&mut self) {
        self.asked = true;
    }

    /// The loop is about to wait, and can time the next frame from there.
    pub(crate) fn timer_ran(&mut self) {
        self.timer_ran = true;
    }

    /// The system delivered a redraw.
    ///
    /// The timer runs between any two of them, except while the system holds the
    /// loop: Windows does for as long as a window is moved or resized, and only
    /// delivers messages. Nothing but the next redraw can continue the drawing
    /// then, so it goes on at the display's rate, or a window held still in
    /// mid-move would freeze until it is let go.
    pub(crate) fn redrawing(&mut self, now: Instant) {
        let asked = std::mem::take(&mut self.asked);
        let timer_ran = std::mem::take(&mut self.timer_ran);
        if !asked || !timer_ran {
            self.wake(now);
        }
    }

    fn interacting(&self, now: Instant) -> bool {
        now.saturating_duration_since(self.last_activity) < INTERACTION
    }

    /// The picture stopped changing: no animation is running.
    fn settled(&self) -> bool {
        self.unchanged >= SETTLED_FRAMES
    }

    fn at_rest(&self, now: Instant) -> bool {
        !self.unpresented && self.settled() && !self.interacting(now)
    }

    /// The least time between the last frame and the next. Zero means that the
    /// display sets the pace: presenting waits for it.
    pub(crate) fn interval(&self, now: Instant) -> Duration {
        if self.at_rest(now) {
            REST_INTERVAL
        } else if self.unpresented || !self.interacting(now) {
            FRAME_INTERVAL
        } else {
            Duration::ZERO
        }
    }

    /// The time step for animations, in seconds, given the time since the last
    /// frame. An animation that starts from a settled picture starts now: with
    /// the pause before it counted in, a hover transition would begin a third of
    /// the way through.
    pub(crate) fn delta_time(&self, since_last_frame: Duration) -> f32 {
        let longest = if self.settled() {
            FRAME_INTERVAL
        } else {
            Duration::from_millis(100)
        };
        since_last_frame.min(longest).as_secs_f32()
    }

    /// Take note of a newly built frame; returns whether it must be presented.
    pub(crate) fn needs_present(&mut self, frame: &PaintList, now: Instant) -> bool {
        let was_at_rest = self.at_rest(now);
        let same = self
            .on_screen
            .as_ref()
            .is_some_and(|shown| frame.same_picture(shown));
        self.unchanged = if same {
            self.unchanged.saturating_add(1)
        } else {
            0
        };
        let refresh = now.saturating_duration_since(self.presented_at) >= REFRESH_INTERVAL;
        !same || !was_at_rest || refresh
    }

    /// `frame` reached the display.
    pub(crate) fn presented(&mut self, mut frame: PaintList, now: Instant) {
        // Uploaded by now, and never compared: do not hold on to the pixels.
        frame.created = Vec::new();
        frame.updated = Vec::new();
        frame.dropped = Vec::new();
        self.on_screen = Some(frame);
        self.presented_at = now;
        self.unpresented = false;
    }

    /// The frame did not reach the display (minimised window, a swapchain that
    /// has to be rebuilt first, a failed frame).
    pub(crate) fn not_presented(&mut self) {
        self.on_screen = None;
        self.unchanged = 0;
        self.unpresented = true;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use rift_desktop::gfx::paint::{Color, Prim, Rect, TextureUpload};

    const MS: Duration = Duration::from_millis(1);

    /// A frame with one rectangle at `x`.
    fn picture(x: f32) -> PaintList {
        let mut paint = PaintList::default();
        paint.push(Prim::rect(Rect::new(x, 0.0, 10.0, 10.0), Color::WHITE));
        paint
    }

    /// Build and, if asked to, present one frame; returns whether it was.
    fn step(pacer: &mut FramePacer, frame: PaintList, now: Instant) -> bool {
        let present = pacer.needs_present(&frame, now);
        if present {
            pacer.presented(frame, now);
        }
        present
    }

    /// A pacer that has shown the same picture until well after the last input.
    fn at_rest() -> (FramePacer, Instant) {
        let start = Instant::now();
        let mut pacer = FramePacer::new(start);
        let mut now = start;
        for _ in 0..60 {
            step(&mut pacer, picture(0.0), now);
            now += FRAME_INTERVAL;
        }
        assert_eq!(pacer.interval(now), REST_INTERVAL);
        (pacer, now)
    }

    #[test]
    fn a_picture_at_rest_is_looked_at_but_not_drawn() {
        let (mut pacer, start) = at_rest();
        let mut presents = 0;
        for look in 0..100 {
            let now = start + REST_INTERVAL * look;
            assert_eq!(pacer.interval(now), REST_INTERVAL);
            presents += u32::from(step(&mut pacer, picture(0.0), now));
        }
        assert!(
            (4..=6).contains(&presents),
            "five seconds at rest need one refresh each, not {presents}"
        );
    }

    /// Nothing has to announce a change: the first different frame is drawn at
    /// once and the frames after it come at animation speed.
    #[test]
    fn a_change_nobody_announced_ends_the_rest() {
        let (mut pacer, now) = at_rest();
        assert!(!step(&mut pacer, picture(0.0), now));
        let now = now + REST_INTERVAL;
        assert!(step(&mut pacer, picture(1.0), now));
        assert_eq!(pacer.interval(now), FRAME_INTERVAL);
        // It settles again right away when that was all.
        for frame in 1..=SETTLED_FRAMES {
            step(&mut pacer, picture(1.0), now + FRAME_INTERVAL * frame);
        }
        assert_eq!(pacer.interval(now + 5 * FRAME_INTERVAL), REST_INTERVAL);
    }

    /// New pixels in a texture change the screen without changing a primitive.
    #[test]
    fn a_texture_upload_is_never_skipped() {
        let (mut pacer, now) = at_rest();
        let mut frame = picture(0.0);
        frame
            .created
            .push(TextureUpload::new(7, 1, 1, vec![255; 4]));
        assert!(step(&mut pacer, frame, now));
        let kept = pacer.on_screen.as_ref().expect("a picture");
        assert!(kept.created.is_empty(), "the pixels are not kept around");
    }

    #[test]
    fn input_brings_back_the_display_rate_at_once() {
        let (mut pacer, now) = at_rest();
        pacer.wake(now);
        assert_eq!(pacer.interval(now), Duration::ZERO);
        assert!(
            step(&mut pacer, picture(0.0), now),
            "an exposed or resized window is redrawn even if nothing changed"
        );
        assert_eq!(pacer.interval(now + 499 * MS), Duration::ZERO);
        assert_eq!(pacer.interval(now + INTERACTION), REST_INTERVAL);
    }

    /// The equalizer bars of a playing track: every frame differs, and nobody is
    /// touching the window.
    #[test]
    fn an_animation_without_input_runs_at_sixty_frames() {
        let (mut pacer, start) = at_rest();
        for frame in 1..200u16 {
            let now = start + FRAME_INTERVAL * u32::from(frame);
            assert!(step(&mut pacer, picture(f32::from(frame)), now));
            assert_eq!(pacer.interval(now), FRAME_INTERVAL);
        }
    }

    /// While frames are presented and the user is active the present is the
    /// throttle. A frame that was not presented (minimised, renderer failing)
    /// must wait out the frame interval or the loop spins a core, and must not
    /// count as being on screen.
    #[test]
    fn unpresented_frames_are_paced_by_the_timer() {
        let (mut pacer, now) = at_rest();
        pacer.wake(now);
        assert!(pacer.needs_present(&picture(0.0), now));
        pacer.not_presented();
        assert_eq!(pacer.interval(now), FRAME_INTERVAL);
        let later = now + 10 * INTERACTION;
        assert_eq!(pacer.interval(later), FRAME_INTERVAL, "keeps trying");
        assert!(pacer.needs_present(&picture(0.0), later));
        pacer.presented(picture(0.0), later);
        pacer.wake(later);
        assert_eq!(pacer.interval(later), Duration::ZERO);
    }

    /// Windows holds the loop while a window is moved: redraws are delivered, the
    /// timer never runs. A window held still (no events at all) must go on
    /// drawing, each redraw asking for the next.
    #[test]
    fn drawing_goes_on_while_the_system_holds_the_loop() {
        let (mut pacer, start) = at_rest();
        pacer.timer_ran();
        pacer.wake(start); // the press on the title bar
        let mut now = start;
        for frame in 0..2000 {
            pacer.asking();
            pacer.redrawing(now);
            assert!(step(&mut pacer, picture(0.0), now), "frame {frame}");
            assert_eq!(pacer.interval(now), Duration::ZERO, "frame {frame}");
            now += 4 * MS;
        }
        // Let go: the timer runs again and the picture comes to rest.
        for _ in 0..200 {
            pacer.timer_ran();
            pacer.asking();
            pacer.redrawing(now);
            step(&mut pacer, picture(0.0), now);
            now += 4 * MS;
        }
        assert_eq!(pacer.interval(now), REST_INTERVAL);
    }

    /// The loop's own looks at a picture at rest must not wake it; a repaint the
    /// system wants must.
    #[test]
    fn only_a_redraw_nobody_asked_for_ends_the_rest() {
        let (mut pacer, now) = at_rest();
        pacer.timer_ran();
        pacer.asking();
        pacer.redrawing(now);
        assert_eq!(pacer.interval(now), REST_INTERVAL);
        pacer.timer_ran();
        pacer.redrawing(now);
        assert_eq!(pacer.interval(now), Duration::ZERO);
    }

    /// A transition that ends a rest starts at its beginning.
    #[test]
    fn a_rest_is_not_part_of_the_next_animation_step() {
        let (mut pacer, now) = at_rest();
        assert_eq!(pacer.delta_time(5 * MS), 0.005);
        assert_eq!(pacer.delta_time(40 * MS), 0.016);
        // Once something moves, a slow frame is caught up on, within reason.
        step(&mut pacer, picture(2.0), now);
        assert_eq!(pacer.delta_time(40 * MS), 0.04);
        assert_eq!(pacer.delta_time(Duration::from_secs(9)), 0.1);
    }
}
