//! Result of a tile-based frame comparison. The computation lives in `spectrum-photon`;
//! this type is the shared, backend-independent result so CPU and GPU diffs can be
//! compared for exact equality.

use crate::{ErrorKind, SpectrumError};

/// A rectangle in surface physical pixels.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Rect {
    pub x: u32,
    pub y: u32,
    pub width: u32,
    pub height: u32,
}

/// Which fixed-size tiles of a frame differ from another frame. Edge tiles are
/// smaller when the frame size is not a multiple of the tile size. The bitset is
/// small (about 64 bytes for 1080p with 64 px tiles), so it is cheap to keep long.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TileDiff {
    width: u32,
    height: u32,
    tile: u32,
    tiles_x: u32,
    tiles_y: u32,
    bits: Vec<u64>,
    changed: usize,
}

impl TileDiff {
    /// An all-unchanged result. `tile` is clamped to at least 1.
    ///
    /// Returns `quota_exceeded` if the tile grid cannot be indexed or its bitset
    /// cannot be reserved on this target.
    pub fn new(width: u32, height: u32, tile: u32) -> Result<Self, SpectrumError> {
        let tile = tile.max(1);
        let tiles_x = width.div_ceil(tile);
        let tiles_y = height.div_ceil(tile);
        let count = tile_count_with_limit(tiles_x, tiles_y, usize::MAX as u64)
            .and_then(|count| usize::try_from(count).ok())
            .ok_or_else(|| {
                SpectrumError::new(
                    ErrorKind::QuotaExceeded,
                    "tile grid exceeds this target's addressable capacity",
                )
            })?;
        let word_count = count.div_ceil(64);
        let mut bits = Vec::new();
        bits.try_reserve_exact(word_count).map_err(|_| {
            SpectrumError::new(
                ErrorKind::QuotaExceeded,
                "unable to reserve the tile-diff bitset",
            )
        })?;
        bits.resize(word_count, 0);
        Ok(Self {
            width,
            height,
            tile,
            tiles_x,
            tiles_y,
            bits,
            changed: 0,
        })
    }

    pub fn tile_size(&self) -> u32 {
        self.tile
    }

    /// Tile grid size as (columns, rows).
    pub fn tiles(&self) -> (u32, u32) {
        (self.tiles_x, self.tiles_y)
    }

    /// Frame size in pixels as (width, height).
    pub fn dimensions(&self) -> (u32, u32) {
        (self.width, self.height)
    }

    fn index(&self, tx: u32, ty: u32) -> Option<usize> {
        (tx < self.tiles_x && ty < self.tiles_y)
            .then(|| ty as usize * self.tiles_x as usize + tx as usize)
    }

    /// Marks a tile as changed. Returns false if the tile is outside the grid.
    pub fn mark_changed(&mut self, tx: u32, ty: u32) -> bool {
        let Some(i) = self.index(tx, ty) else {
            return false;
        };
        let (word, bit) = (i / 64, i % 64);
        if self.bits[word] >> bit & 1 == 0 {
            self.bits[word] |= 1 << bit;
            self.changed += 1;
        }
        true
    }

    /// False for tiles outside the grid.
    pub fn is_changed(&self, tx: u32, ty: u32) -> bool {
        self.index(tx, ty)
            .is_some_and(|i| self.bits[i / 64] >> (i % 64) & 1 == 1)
    }

    /// Number of changed tiles, bounded by the addressable tile grid.
    pub fn changed_count(&self) -> usize {
        self.changed
    }

    pub fn is_identical(&self) -> bool {
        self.changed == 0
    }

    /// Pixel rectangle of a tile, clipped to the frame. `None` outside the grid.
    pub fn tile_rect(&self, tx: u32, ty: u32) -> Option<Rect> {
        self.index(tx, ty)?;
        let (x, y) = (tx * self.tile, ty * self.tile);
        Some(Rect {
            x,
            y,
            width: self.tile.min(self.width - x),
            height: self.tile.min(self.height - y),
        })
    }

    /// Changed tiles as rectangles, in row-major order.
    pub fn changed_rects(&self) -> Vec<Rect> {
        let mut out = Vec::with_capacity(self.changed);
        for ty in 0..self.tiles_y {
            for tx in 0..self.tiles_x {
                if self.is_changed(tx, ty)
                    && let Some(r) = self.tile_rect(tx, ty)
                {
                    out.push(r);
                }
            }
        }
        out
    }

    /// Smallest rectangle containing every changed tile.
    pub fn bounding_box(&self) -> Option<Rect> {
        let mut rects = self.changed_rects().into_iter();
        let first = rects.next()?;
        let (mut x0, mut y0) = (first.x, first.y);
        let (mut x1, mut y1) = (first.x + first.width, first.y + first.height);
        for r in rects {
            x0 = x0.min(r.x);
            y0 = y0.min(r.y);
            x1 = x1.max(r.x + r.width);
            y1 = y1.max(r.y + r.height);
        }
        Some(Rect {
            x: x0,
            y: y0,
            width: x1 - x0,
            height: y1 - y0,
        })
    }
}

/// Checks tile-grid arithmetic independently of allocation. `max_tiles` lets
/// tests exercise a narrower target's address-space limit without allocating.
fn tile_count_with_limit(tiles_x: u32, tiles_y: u32, max_tiles: u64) -> Option<u64> {
    let count = u64::from(tiles_x).checked_mul(u64::from(tiles_y))?;
    (count <= max_tiles).then_some(count)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn grid_rounds_up_and_edge_tiles_are_clipped() {
        let d = TileDiff::new(70, 130, 64).unwrap();
        assert_eq!(d.tiles(), (2, 3));
        assert_eq!(
            d.tile_rect(1, 2),
            Some(Rect {
                x: 64,
                y: 128,
                width: 6,
                height: 2
            })
        );
        assert_eq!(d.tile_rect(2, 0), None);
    }

    #[test]
    fn marking_is_idempotent_and_range_checked() {
        let mut d = TileDiff::new(16, 16, 8).unwrap();
        assert!(d.is_identical());
        assert!(d.mark_changed(1, 0));
        assert!(d.mark_changed(1, 0));
        assert!(!d.mark_changed(2, 0));
        assert_eq!(d.changed_count(), 1);
        assert!(d.is_changed(1, 0));
        assert!(!d.is_changed(0, 0));
        assert!(!d.is_changed(9, 9));
    }

    #[test]
    fn bitset_spans_multiple_words() {
        // 25 x 25 tiles = 625 bits across 10 words.
        let mut d = TileDiff::new(200, 200, 8).unwrap();
        assert_eq!(d.tiles(), (25, 25));
        assert!(d.mark_changed(24, 24));
        assert!(d.mark_changed(0, 0));
        assert!(d.is_changed(24, 24) && d.is_changed(0, 0));
        assert!(!d.is_changed(23, 24));
        assert_eq!(d.changed_count(), 2);
    }

    #[test]
    fn rects_and_bounding_box_cover_changed_tiles() {
        let mut d = TileDiff::new(20, 20, 8).unwrap();
        assert_eq!(d.bounding_box(), None);
        d.mark_changed(0, 0);
        d.mark_changed(2, 1);
        assert_eq!(d.changed_rects().len(), 2);
        assert_eq!(
            d.bounding_box(),
            Some(Rect {
                x: 0,
                y: 0,
                width: 20,
                height: 16
            })
        );
    }

    #[test]
    fn zero_tile_size_is_clamped() {
        assert_eq!(TileDiff::new(4, 4, 0).unwrap().tile_size(), 1);
    }

    #[test]
    fn tile_count_respects_a_narrow_target_limit_without_allocating() {
        let simulated_32_bit_limit = u64::from(u32::MAX);
        assert_eq!(
            tile_count_with_limit(u32::MAX, 2, simulated_32_bit_limit),
            None
        );
    }

    #[test]
    fn tile_count_exceeds_u32_without_allocating() {
        let count = tile_count_with_limit(u32::MAX, 2, u64::MAX).unwrap();
        assert!(count > u64::from(u32::MAX));
    }
}
