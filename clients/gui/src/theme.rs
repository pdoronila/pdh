//! Colors (a dark theme, matching the TUI's palette).

use gpui::{Hsla, rgb, rgba};

pub fn bg() -> Hsla {
    rgb(0x1e1f22).into()
}
pub fn surface() -> Hsla {
    rgb(0x2b2d31).into()
}
pub fn raised() -> Hsla {
    rgb(0x35373c).into()
}
pub fn border() -> Hsla {
    rgb(0x3c3f45).into()
}
/// The line between two rows: fainter than a box's border.
pub fn line() -> Hsla {
    rgb(0x2e3035).into()
}
/// A switch that is on: the accent, quieter, as a page may have many.
pub fn switch_on() -> Hsla {
    rgb(0x3d7f88).into()
}
pub fn fg() -> Hsla {
    rgb(0xdcdfe4).into()
}
pub fn dim() -> Hsla {
    rgb(0x8a8f98).into()
}
pub fn accent() -> Hsla {
    rgb(0x56b6c2).into()
}
pub fn green() -> Hsla {
    rgb(0x98c379).into()
}
pub fn red() -> Hsla {
    rgb(0xe06c75).into()
}
pub fn yellow() -> Hsla {
    rgb(0xe5c07b).into()
}
pub fn purple() -> Hsla {
    rgb(0xc678dd).into()
}
/// The colour of the `i`th series in a chart (by rank): six distinct colours,
/// then dim for the rest.
pub fn series(i: usize) -> Hsla {
    match i {
        0 => accent(),
        1 => green(),
        2 => purple(),
        3 => yellow(),
        4 => blue(),
        5 => red(),
        _ => dim(),
    }
}
/// A highlighted span's colour (One Dark, like the rest of the palette).
pub fn code(kind: pdh_client::highlight::Kind) -> Hsla {
    use pdh_client::highlight::Kind;
    match kind {
        Kind::Plain => fg(),
        Kind::Keyword => purple(),
        Kind::String | Kind::Added => green(),
        Kind::Number | Kind::Constant => rgb(0xd19a66).into(),
        Kind::Comment | Kind::Punct => dim(),
        Kind::Type => yellow(),
        Kind::Function => blue(),
        Kind::Property | Kind::Variable | Kind::Removed => red(),
        Kind::Meta => accent(),
    }
}
pub fn code_bg() -> Hsla {
    rgb(0x16171a).into()
}
pub fn selection() -> Hsla {
    rgba(0x56b6c255).into()
}
pub fn scrim() -> Hsla {
    rgba(0x0000_0099).into()
}
pub fn blue() -> Hsla {
    rgb(0x61afef).into()
}

/// The color a view `tone` names (ADR 0017); unknown tones are dim.
pub fn tone(tone: &str) -> Hsla {
    match tone {
        "user" => blue(),
        "context" => purple(),
        "model" => green(),
        "tool" => yellow(),
        "subagent" => accent(),
        "error" => red(),
        "ok" => green(),
        "warn" => yellow(),
        _ => dim(),
    }
}
