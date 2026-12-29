//! Positions on the desktop, counted from the top left of the main display.
//! macOS uses its own types and points; on Windows these are physical pixels.

#[cfg(target_os = "macos")]
pub use core_graphics::geometry::{CGPoint as Point, CGRect as Rect, CGSize as Size};

#[cfg(windows)]
pub use plain::{Point, Rect, Size};

/// The largest picture to send. Its longest side matters to the models, its area to the price.
#[derive(Clone, Copy)]
pub struct Limits {
    pub side: f64,
    pub pixels: f64,
}

/// How sharp a picture of a window is, where 1 is the size that the system draws things at. About as sharp
/// as a whole 1920x1080 display is in the largest picture, which is enough to read ordinary text.
pub const SHARP: f64 = 0.65;

/// A zoom into something small is enlarged up to this side, so that it does not come out tiny.
const CLEAR: f64 = 600.0;

/// The most a zoom is enlarged, if the display really has `real` pixels for each unit of the desktop. More
/// than that would cost tokens and show nothing new.
pub fn closest(size: Size, real: f64) -> f64 {
    real.max((CLEAR / size.width.max(size.height)).min(2.0))
}

impl Limits {
    /// Pixels in the picture for each unit of the desktop, `most` at the most.
    pub fn scale(&self, size: Size, most: f64) -> f64 {
        (self.side / size.width.max(size.height)).min((self.pixels / (size.width * size.height)).sqrt()).min(most)
    }
}

pub fn center(r: Rect) -> Point {
    Point::new(r.origin.x + r.size.width / 2.0, r.origin.y + r.size.height / 2.0)
}

pub fn intersect(a: Rect, b: Rect) -> Option<Rect> {
    let x0 = a.origin.x.max(b.origin.x);
    let y0 = a.origin.y.max(b.origin.y);
    let x1 = (a.origin.x + a.size.width).min(b.origin.x + b.size.width);
    let y1 = (a.origin.y + a.size.height).min(b.origin.y + b.size.height);
    (x1 - x0 >= 2.0 && y1 - y0 >= 2.0).then(|| Rect::new(&Point::new(x0, y0), &Size::new(x1 - x0, y1 - y0)))
}

fn union(a: Rect, b: Rect) -> Rect {
    let (x, y) = (a.origin.x.min(b.origin.x), a.origin.y.min(b.origin.y));
    let right = (a.origin.x + a.size.width).max(b.origin.x + b.size.width);
    let bottom = (a.origin.y + a.size.height).max(b.origin.y + b.size.height);
    Rect::new(&Point::new(x, y), &Size::new(right - x, bottom - y))
}

/// The part of the display worth a picture: the window with the menus and dialogs `over` it, and some of
/// what is around a small one. None if that is nearly the whole display anyway.
pub fn view(display: Rect, window: Option<Rect>, over: &[Rect]) -> Option<Rect> {
    let window = intersect(window?, display)?;
    let all = over.iter().filter_map(|o| intersect(*o, display)).fold(window, union);
    let (w, h) = (all.size.width.max(640.0).min(display.size.width), all.size.height.max(480.0).min(display.size.height));
    let middle = center(all);
    let within = |middle: f64, size: f64, start: f64, room: f64| (middle - size / 2.0).clamp(start, start + room - size);
    let x = within(middle.x, w, display.origin.x, display.size.width);
    let y = within(middle.y, h, display.origin.y, display.size.height);
    (w * h < 0.85 * display.size.width * display.size.height).then(|| Rect::new(&Point::new(x, y), &Size::new(w, h)))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn rect(x: f64, y: f64, w: f64, h: f64) -> Rect {
        Rect::new(&Point::new(x, y), &Size::new(w, h))
    }

    /// The Mac's own types cannot be compared.
    fn numbers(r: Option<Rect>) -> Option<[f64; 4]> {
        r.map(|r| [r.origin.x, r.origin.y, r.size.width, r.size.height])
    }

    #[test]
    fn a_picture_shows_the_window_and_what_is_over_it() {
        let display = rect(-2560.0, 0.0, 2560.0, 1440.0);
        let window = rect(-2000.0, 200.0, 1000.0, 800.0);
        assert_eq!(numbers(view(display, Some(window), &[])), Some([-2000.0, 200.0, 1000.0, 800.0]));
        // A menu that hangs out of the window counts, but not the part that is off the display.
        assert_eq!(numbers(view(display, Some(window), &[rect(-1100.0, 900.0, 300.0, 700.0)])), Some([-2000.0, 200.0, 1200.0, 1240.0]));
        // A small dialog in a corner keeps some of its surroundings, and stays on the display.
        assert_eq!(numbers(view(display, Some(rect(-200.0, 0.0, 200.0, 100.0)), &[])), Some([-640.0, 0.0, 640.0, 480.0]));
        for whole in [Some(rect(-2560.0, 30.0, 2560.0, 1410.0)), Some(rect(100.0, 0.0, 800.0, 600.0)), None] {
            assert_eq!(numbers(view(display, whole, &[])), None);
        }
    }

    #[test]
    fn pictures_are_limited_by_area_and_zooms_by_what_the_display_has() {
        let limits = Limits { side: 1200.0, pixels: 900_000.0 };
        assert_eq!(limits.scale(Size::new(3840.0, 2160.0), 1.0), 0.3125);
        assert_eq!(limits.scale(Size::new(800.0, 600.0), SHARP), SHARP);
        let square = limits.scale(Size::new(2000.0, 2000.0), 1.0) * 2000.0;
        assert!((square * square - 900_000.0).abs() < 1.0);
        for (w, h, real, most) in [(700.0, 500.0, 1.0, 1.0), (500.0, 400.0, 1.0, 1.2), (100.0, 60.0, 1.0, 2.0), (400.0, 300.0, 2.0, 2.0)] {
            assert_eq!(closest(Size::new(w, h), real), most);
        }
    }
}

#[cfg(windows)]
mod plain {
    #[derive(Clone, Copy, Debug, Default, PartialEq)]
    pub struct Point {
        pub x: f64,
        pub y: f64,
    }

    #[derive(Clone, Copy, Debug, Default, PartialEq)]
    pub struct Size {
        pub width: f64,
        pub height: f64,
    }

    #[derive(Clone, Copy, Debug, Default, PartialEq)]
    pub struct Rect {
        pub origin: Point,
        pub size: Size,
    }

    impl Point {
        pub fn new(x: f64, y: f64) -> Self {
            Point { x, y }
        }
    }

    impl Size {
        pub fn new(width: f64, height: f64) -> Self {
            Size { width, height }
        }
    }

    impl Rect {
        pub fn new(origin: &Point, size: &Size) -> Self {
            Rect { origin: *origin, size: *size }
        }

        pub fn contains(&self, p: &Point) -> bool {
            p.x >= self.origin.x && p.y >= self.origin.y && p.x < self.origin.x + self.size.width && p.y < self.origin.y + self.size.height
        }
    }
}
