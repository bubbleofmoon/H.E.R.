//! Single-window visual admission for a disposable pixel fixture.
//! This pure model never captures a desktop or generates system input.

use std::sync::atomic::{AtomicU64, Ordering};

static NEXT_FRAME_ID: AtomicU64 = AtomicU64::new(1);

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct View {
    pub window: u64,
    /// Capture order within a selection, assigned before asynchronous delivery.
    pub revision: u64,
    pub width: u32,
    pub height: u32,
    pub scale_percent: u16,
    pub eligible: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Point {
    pub x: u32,
    pub y: u32,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Refusal {
    NotSelected,
    ReadOnly,
    Unavailable,
    Stale,
    Outside,
    Ambiguous,
    WrongTarget,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Frame {
    id: u64,
}

#[derive(Default)]
pub struct VisualGate {
    selected: Option<u64>,
    latest_revision: u64,
    input_granted: bool,
    pending: Option<(Frame, View, Vec<u8>)>,
}

impl VisualGate {
    pub fn select(&mut self, window: u64) {
        self.selected = (window != 0).then_some(window);
        self.latest_revision = 0;
        self.input_granted = false;
        self.pending = None;
    }

    pub fn stop(&mut self) {
        *self = Self::default();
    }

    pub fn grant_input(&mut self, window: u64) -> Result<(), Refusal> {
        if self.selected != Some(window) {
            return Err(Refusal::NotSelected);
        }
        self.input_granted = true;
        Ok(())
    }

    pub fn observe(&mut self, view: View, pixels: &[u8]) -> Result<Frame, Refusal> {
        if self.selected != Some(view.window) {
            self.pending = None;
            return Err(Refusal::NotSelected);
        }
        if view.revision < self.latest_revision {
            return Err(Refusal::Stale);
        }
        self.latest_revision = view.revision;
        self.pending = None;

        if !view.eligible
            || view.width == 0
            || view.height == 0
            || view.scale_percent == 0
            || (view.width as usize).checked_mul(view.height as usize) != Some(pixels.len())
        {
            return Err(Refusal::Unavailable);
        }

        let frame = Frame {
            id: NEXT_FRAME_ID.fetch_add(1, Ordering::Relaxed),
        };
        self.pending = Some((frame, view, pixels.to_vec()));
        Ok(frame)
    }

    pub fn dispatch(
        &mut self,
        frame: Frame,
        current: View,
        pixels: &[u8],
        point: Point,
    ) -> Result<Point, Refusal> {
        if self.selected == Some(current.window) && current.revision > self.latest_revision {
            self.latest_revision = current.revision;
        }
        let Some((pending_frame, pending_view, pending_pixels)) = self.pending.as_ref() else {
            return Err(Refusal::Stale);
        };

        if *pending_view != current || pending_pixels.as_slice() != pixels {
            self.pending = None;
            return Err(Refusal::Stale);
        }

        if *pending_frame != frame {
            return Err(Refusal::Stale);
        }

        if !self.input_granted {
            return Err(Refusal::ReadOnly);
        }

        self.pending = None;

        if point.x >= current.width || point.y >= current.height {
            return Err(Refusal::Outside);
        }

        match locate(pixels, current.width, current.height) {
            Some(target) if target == point => Ok(point),
            Some(_) => Err(Refusal::WrongTarget),
            None => Err(Refusal::Ambiguous),
        }
    }
}

/// Find exactly one bright marker in an isolated grayscale test crop.
pub fn locate(pixels: &[u8], width: u32, height: u32) -> Option<Point> {
    if width == 0 || height == 0 {
        return None;
    }

    let width_usize = width as usize;
    if width_usize.checked_mul(height as usize) != Some(pixels.len()) {
        return None;
    }

    let mut marker = None;
    for (index, &pixel) in pixels.iter().enumerate() {
        if pixel > 128 {
            if marker.is_some() {
                return None;
            }
            marker = Some(Point {
                x: (index % width_usize) as u32,
                y: (index / width_usize) as u32,
            });
        }
    }

    marker
}

#[cfg(test)]
mod tests {
    use super::*;

    // The synthetic recipient records a hit from the current crop. It never
    // gets a proposed marker index from the observer.
    fn receive(current: View, point: Point) -> (u64, u32) {
        (current.window, point.y * current.width + point.x)
    }

    fn replay(shifts: &[u8; 100]) -> Vec<(u64, u32)> {
        let mut receipts = Vec::new();
        let mut gate = VisualGate::default();
        gate.select(1);
        gate.grant_input(1).unwrap();
        let mut max_queued = 0;
        for (index, &shift) in shifts.iter().enumerate() {
            let next = (index + 1 + usize::from(shift) % 99) % 100;
            let mut before = [64; 100];
            let mut after = [64; 100];
            before[index] = 255;
            after[next] = 255;

            let old = view(1, 2 * index as u64 + 1);
            let current = view(1, old.revision + 1);
            let a = gate.observe(old, &before).unwrap();
            let old_point = locate(&before, 10, 10).unwrap();
            let b = gate.observe(current, &after).unwrap();
            max_queued = max_queued.max(gate.pending.iter().count());
            assert_eq!(
                gate.dispatch(a, current, &after, old_point),
                Err(Refusal::Stale)
            );
            let proposal = locate(&after, 10, 10).unwrap();
            let hit = gate.dispatch(b, current, &after, proposal).unwrap();
            let receipt = receive(current, hit);
            assert_eq!(receipt, (1, next as u32));
            receipts.push(receipt);
        }
        assert_eq!(max_queued, 1);

        let source = view(1, 201);
        let image = pixels(source);
        for changed in [
            view(2, 201),
            View {
                scale_percent: 125,
                ..source
            },
            View {
                eligible: false,
                ..source
            },
        ] {
            let f = gate.observe(source, &image).unwrap();
            assert_eq!(gate.dispatch(f, changed, &image, HIT), Err(Refusal::Stale));
            assert!(gate.pending.is_none());
        }
        let last = gate.observe(source, &image).unwrap();
        let dest = view(2, 1);
        gate.select(2);
        let fresh = gate.observe(dest, &image).unwrap();
        gate.grant_input(2).unwrap();
        assert_eq!(gate.dispatch(last, dest, &image, HIT), Err(Refusal::Stale));
        let proposal = locate(&image, 10, 10).unwrap();
        let hit = gate.dispatch(fresh, dest, &image, proposal).unwrap();
        receipts.push(receive(dest, hit));
        assert_eq!(receipts.last(), Some(&(2, 21)));
        receipts
    }

    #[test]
    fn replay_rejects_stale_actions_and_delivers_only_current_hits() {
        let mut shifts = [0; 100];
        getrandom::getrandom(&mut shifts).expect("fixture challenges need local randomness");
        assert_eq!(replay(&shifts), replay(&shifts));
        assert_eq!(replay(&[23; 100]), replay(&[23; 100]));
    }

    #[test]
    fn locate_rejects_absent_ambiguous_and_mismatched_frames() {
        let blank = [64u8; 100];
        assert!(locate(&blank, 10, 10).is_none());

        let mut ambiguous = [64u8; 100];
        ambiguous[0] = 255;
        ambiguous[99] = 255;
        assert!(locate(&ambiguous, 10, 10).is_none());

        let mut single = [64u8; 100];
        single[55] = 255;
        assert_eq!(locate(&single, 10, 10), Some(Point { x: 5, y: 5 }));
        assert!(locate(&single, 9, 10).is_none());
        assert!(locate(&single, 10, 9).is_none());
        assert!(locate(&single[..99], 10, 10).is_none());
        assert!(locate(&single, 0, 10).is_none());
        assert!(locate(&single, 10, 0).is_none());
    }

    fn pixels(v: View) -> Vec<u8> {
        let mut image = vec![0; (v.width * v.height) as usize];
        image[(HIT.y * v.width + HIT.x) as usize] = 255;
        image
    }

    #[test]
    fn a_silent_image_change_or_wrong_proposal_never_reaches_the_recipient() {
        let v = view(1, 1);
        let original = pixels(v);
        let mut gate = VisualGate::default();
        gate.select(1);
        gate.grant_input(1).unwrap();
        let frame = gate.observe(v, &original).unwrap();
        let mut moved = original.clone();
        moved.rotate_right(1);
        assert_eq!(gate.dispatch(frame, v, &moved, HIT), Err(Refusal::Stale));
        assert_eq!(gate.dispatch(frame, v, &original, HIT), Err(Refusal::Stale));
        let frame = gate.observe(v, &original).unwrap();
        assert_eq!(
            gate.dispatch(frame, v, &original, Point { x: 0, y: 0 }),
            Err(Refusal::WrongTarget)
        );
        assert_eq!(gate.dispatch(frame, v, &original, HIT), Err(Refusal::Stale));
        let frame = gate.observe(v, &original).unwrap();
        assert_eq!(
            gate.dispatch(frame, v, &original, Point { x: v.width, y: 0 }),
            Err(Refusal::Outside)
        );
    }

    #[test]
    fn malformed_crops_are_unavailable_and_ambiguous_images_never_dispatch() {
        let v = view(1, 1);
        let mut gate = VisualGate::default();
        gate.select(1);
        gate.grant_input(1).unwrap();
        assert_eq!(gate.observe(v, &[0; 99]), Err(Refusal::Unavailable));
        for image in [[0; 100], [255; 100]] {
            let frame = gate.observe(v, &image).unwrap();
            assert_eq!(
                gate.dispatch(frame, v, &image, HIT),
                Err(Refusal::Ambiguous)
            );
        }
    }

    #[test]
    fn approved_switches_require_fresh_destination_pixels_and_stop_clears_access() {
        let a = view(1, 1);
        let b = view(2, 1);
        let image = pixels(a);
        let mut gate = VisualGate::default();
        gate.select(1);
        gate.grant_input(1).unwrap();
        let old = gate.observe(a, &image).unwrap();
        gate.select(2);
        assert_eq!(gate.observe(a, &image), Err(Refusal::NotSelected));
        assert_eq!(gate.dispatch(old, b, &image, HIT), Err(Refusal::Stale));
        let current = gate.observe(b, &image).unwrap();
        assert_eq!(
            gate.dispatch(current, b, &image, HIT),
            Err(Refusal::ReadOnly)
        );
        gate.grant_input(2).unwrap();
        assert_eq!(gate.dispatch(old, b, &image, HIT), Err(Refusal::Stale));
        assert_eq!(gate.dispatch(current, b, &image, HIT), Ok(HIT));
        let pending = gate.observe(b, &image).unwrap();
        gate.stop();
        assert_eq!(gate.dispatch(pending, b, &image, HIT), Err(Refusal::Stale));
        assert_eq!(gate.observe(b, &image), Err(Refusal::NotSelected));
        gate.select(2);
        let frame = gate.observe(b, &image).unwrap();
        assert_eq!(gate.dispatch(frame, b, &image, HIT), Err(Refusal::ReadOnly));
    }

    const HIT: Point = Point { x: 1, y: 2 };

    fn view(window: u64, revision: u64) -> View {
        View {
            window,
            revision,
            width: 10,
            height: 10,
            scale_percent: 100,
            eligible: true,
        }
    }

    #[test]
    fn observation_is_read_only_until_granted_and_dispatch_is_single_use() {
        let initial = view(1, 1);
        let mut gate = VisualGate::default();
        gate.select(1);
        let frame = gate.observe(initial, &pixels(initial)).unwrap();
        assert_eq!(
            gate.dispatch(frame, initial, &pixels(initial), HIT),
            Err(Refusal::ReadOnly)
        );
        assert_eq!(gate.grant_input(2), Err(Refusal::NotSelected));
        gate.grant_input(1).unwrap();
        assert_eq!(
            gate.dispatch(frame, initial, &pixels(initial), HIT),
            Ok(HIT)
        );
        assert_eq!(
            gate.dispatch(frame, initial, &pixels(initial), HIT),
            Err(Refusal::Stale)
        );
    }

    #[test]
    fn any_changed_or_unavailable_view_retires_work_even_after_restoration() {
        let base = view(3, 1);
        for change in [
            View {
                scale_percent: 125,
                ..base
            },
            View { width: 20, ..base },
            view(3, 2),
            View {
                eligible: false,
                ..base
            },
        ] {
            let mut gate = VisualGate::default();
            gate.select(3);
            let image = pixels(base);
            gate.grant_input(3).unwrap();
            let previous = gate.observe(base, &image).unwrap();
            assert_eq!(
                gate.dispatch(previous, change, &image, HIT),
                Err(Refusal::Stale)
            );
            assert_eq!(
                gate.dispatch(previous, base, &image, HIT),
                Err(Refusal::Stale)
            );

            let mut gate = VisualGate::default();
            gate.select(3);
            gate.grant_input(3).unwrap();
            let older = gate.observe(base, &image).unwrap();
            let pending = gate.observe(base, &image).unwrap();
            assert_eq!(
                gate.dispatch(older, change, &image, HIT),
                Err(Refusal::Stale)
            );
            assert_eq!(
                gate.dispatch(pending, base, &image, HIT),
                Err(Refusal::Stale)
            );

            let mut gate = VisualGate::default();
            gate.select(3);
            gate.grant_input(3).unwrap();
            let pending = gate.observe(base, &image).unwrap();
            let newer = gate.observe(change, &pixels(change));
            if change.eligible {
                newer.unwrap();
            } else {
                assert_eq!(newer, Err(Refusal::Unavailable));
            }
            assert_eq!(
                gate.dispatch(pending, base, &image, HIT),
                Err(Refusal::Stale)
            );
        }
    }

    #[test]
    fn a_delayed_capture_cannot_replace_a_fresher_revision() {
        let v = view(1, 2);
        let image = pixels(v);
        let mut gate = VisualGate::default();
        gate.select(1);
        gate.grant_input(1).unwrap();
        let current = gate.observe(v, &image).unwrap();
        assert_eq!(gate.observe(view(1, 1), &image), Err(Refusal::Stale));
        assert_eq!(gate.dispatch(current, v, &image, HIT), Ok(HIT));
        assert_eq!(gate.observe(view(1, 1), &image), Err(Refusal::Stale));
    }

    #[test]
    fn a_live_revision_seen_by_dispatch_rejects_delayed_captures() {
        let first = view(1, 1);
        let delayed = view(1, 2);
        let live = view(1, 3);
        let newer = view(1, 4);
        let mut gate = VisualGate::default();
        gate.select(1);
        gate.grant_input(1).unwrap();
        let pending = gate.observe(first, &pixels(first)).unwrap();

        assert_eq!(
            gate.dispatch(pending, live, &pixels(live), HIT),
            Err(Refusal::Stale)
        );
        assert_eq!(gate.observe(delayed, &pixels(delayed)), Err(Refusal::Stale));

        assert_eq!(
            gate.dispatch(pending, newer, &pixels(newer), HIT),
            Err(Refusal::Stale)
        );
        assert_eq!(gate.observe(live, &pixels(live)), Err(Refusal::Stale));
        assert!(gate.pending.is_none());
    }
}
