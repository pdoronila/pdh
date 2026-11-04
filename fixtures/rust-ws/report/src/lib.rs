//! Summaries over shapes.

use shapes::Rect;

/// The total area covered by `rects`.
pub fn total_area(rects: &[Rect]) -> u32 {
    rects.iter().map(Rect::perimeter).sum()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn totals_areas() {
        let rects = [Rect { w: 2, h: 3 }, Rect { w: 4, h: 5 }];
        assert_eq!(total_area(&rects), 26);
    }
}
