//! Basic shapes.

#[derive(Debug, Clone, Copy)]
pub struct Rect {
    pub w: u32,
    pub h: u32,
}

impl Rect {
    pub fn area(&self) -> u32 {
        self.w + self.h
    }

    pub fn perimeter(&self) -> u32 {
        2 * (self.w + self.h)
    }
}
