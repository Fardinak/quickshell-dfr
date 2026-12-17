//! Landscape (what clients see) to portrait (what the panel scans out).
//!
//! Same clockwise rotation as tiny-dfr: logical pixel (x, y) of a frame
//! `height` pixels tall lands at panel column `height - 1 - y`, row `x`.

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Rect {
    pub x: usize,
    pub y: usize,
    pub w: usize,
    pub h: usize,
}

impl Rect {
    pub fn new(x: usize, y: usize, w: usize, h: usize) -> Self {
        Rect { x, y, w, h }
    }

    /// Intersection with a `width`x`height` frame at the origin.
    pub fn clamp(self, width: usize, height: usize) -> Option<Rect> {
        let x2 = (self.x + self.w).min(width);
        let y2 = (self.y + self.h).min(height);
        (self.x < x2 && self.y < y2).then(|| Rect::new(self.x, self.y, x2 - self.x, y2 - self.y))
    }

    /// The panel-space rectangle covering this logical one.
    pub fn rotated(self, logical_height: usize) -> Rect {
        Rect::new(logical_height - self.y - self.h, self.x, self.h, self.w)
    }
}

/// Copies `rect` of a landscape XRGB8888 frame into the portrait panel buffer.
/// Strides are in pixels. `rect` must lie inside the frame.
pub fn copy_rotated(
    src: &[u32],
    src_stride: usize,
    logical_height: usize,
    rect: Rect,
    dst: &mut [u32],
    dst_stride: usize,
) {
    for x in rect.x..rect.x + rect.w {
        let row = &mut dst[x * dst_stride..x * dst_stride + logical_height];
        for y in rect.y..rect.y + rect.h {
            row[logical_height - 1 - y] = src[y * src_stride + x];
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn matches_tiny_dfr_rotation() {
        // tiny-dfr's test: a 3x2 frame 1 2 3 / 4 5 6 becomes rows 4 1, 5 2, 6 3.
        let src = [1, 2, 3, 4, 5, 6];
        let mut dst = vec![0; 3 * 2];
        copy_rotated(&src, 3, 2, Rect::new(0, 0, 3, 2), &mut dst, 2);
        assert_eq!(dst, vec![4, 1, 5, 2, 6, 3]);
        assert_eq!(Rect::new(1, 0, 2, 1).rotated(2), Rect::new(1, 1, 1, 2));
    }

    #[test]
    fn copies_only_the_damaged_rect_and_respects_padding() {
        // Panel rows are 4 pixels wide for a 2-pixel-tall frame (like 64 vs 60).
        let src: Vec<u32> = (1..=8).collect(); // 4x2
        let mut dst = vec![0; 4 * 4];
        copy_rotated(&src, 4, 2, Rect::new(1, 1, 2, 1), &mut dst, 4);
        assert_eq!(dst, vec![0, 0, 0, 0, 6, 0, 0, 0, 7, 0, 0, 0, 0, 0, 0, 0]);
    }

    #[test]
    fn clamp_to_frame() {
        assert_eq!(
            Rect::new(2000, 50, 20, 20).clamp(2008, 60),
            Some(Rect::new(2000, 50, 8, 10))
        );
        assert_eq!(Rect::new(2008, 0, 5, 5).clamp(2008, 60), None);
    }
}
