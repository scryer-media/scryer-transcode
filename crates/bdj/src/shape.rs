//! Which pixels a polygon, a line, an oval, a rounded rectangle or a part of
//! one covers, as rectangles.
//!
//! The numbers of a shape come from disc code, so the work goes row by row
//! over the area that can be seen and never over the shape's own size. A
//! shape that would still take too much is given as the box around it.

use crate::record::Rect;
use std::f64::consts::PI;

/// A shape with more corners than this is given as its box.
pub(crate) const MOST_POINTS: usize = 10_000;

/// A shape is given as its box when more rows than this can be seen.
const MOST_ROWS: i64 = 16_384;

/// The most rectangles a shape is made of.
const MOST_SPANS: usize = 8_192;

/// A corner on the surface. It is an origin and an offset of 32 bits each,
/// so the sum needs more.
pub(crate) type Point = (i64, i64);

/// Pixels of a row, from the first to before the second.
type Span = (i64, i64);

#[derive(Clone, Debug)]
pub(crate) enum Figure {
    /// The inside of a polygon: where a line from outside crosses the border
    /// an odd number of times. The last corner is joined to the first.
    Inside(Vec<Point>),
    /// Lines of one pixel from each point to the next.
    Lines(Vec<Point>),
    Round(Round),
}

/// A rectangle with corners cut to quarters of an oval. When they take up
/// all of it, it is an oval.
#[derive(Clone, Copy, Debug)]
pub(crate) struct Round {
    pub left: i64,
    pub top: i64,
    pub width: i64,
    pub height: i64,
    /// The oval the corners are cut out of.
    pub arc_width: i64,
    pub arc_height: i64,
    pub part: Part,
    pub sector: Option<Sector>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Part {
    Whole,
    /// Its border of one pixel.
    Border,
}

/// A slice of an oval, which an angle of its own scale divides: 45 degrees
/// is the direction of the corner of the box around it.
#[derive(Clone, Copy, Debug)]
pub(crate) struct Sector {
    from: (f64, f64),
    to: (f64, f64),
    is_wide: bool,
}

impl Sector {
    /// Degrees, counted against the clock from the right. `None` when the
    /// slice is all of the oval.
    pub fn of(start: i32, extent: i32) -> Option<Sector> {
        let (start, extent) = (i64::from(start), i64::from(extent));
        if extent.abs() >= 360 {
            return None;
        }
        let (from, to) = (start.min(start + extent), start.max(start + extent));
        Some(Sector { from: direction(from), to: direction(to), is_wide: extent.abs() > 180 })
    }

    fn holds(&self, point: (f64, f64)) -> bool {
        let side = |one: (f64, f64), other: (f64, f64)| one.0 * other.1 - one.1 * other.0;
        if self.is_wide { !(side(self.to, point) > 0.0 && side(point, self.from) > 0.0) } else { side(self.from, point) >= 0.0 && side(point, self.to) >= 0.0 }
    }
}

/// The point on a circle of size 1 at an angle in degrees. Worked out with
/// basic arithmetic, which is the same on every machine.
fn direction(degrees: i64) -> (f64, f64) {
    let around = degrees.rem_euclid(360);
    let rest = around % 90;
    let series = |degrees: i64, first: f64, from: u32| {
        let angle = degrees as f64 * PI / 180.0;
        let mut term = first * if from == 1 { angle } else { 1.0 };
        let mut sum = term;
        for step in 1..12u32 {
            let at = f64::from(from + 2 * step);
            term *= -angle * angle / (at * (at - 1.0));
            sum += term;
        }
        sum
    };
    let (sine, cosine) = (|degrees| series(degrees, 1.0, 1), |degrees| series(degrees, 1.0, 0));
    let (x, y) = if rest <= 45 { (cosine(rest), sine(rest)) } else { (sine(90 - rest), cosine(90 - rest)) };
    match around / 90 {
        0 => (x, y),
        1 => (-y, x),
        2 => (-x, -y),
        _ => (y, -x),
    }
}

/// What of a shape can be seen.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Cover {
    /// The box around all of the shape.
    pub place: Rect,
    pub seen: Vec<Rect>,
    /// Whether `seen` is just the pixels of the shape and not the box.
    pub exact: bool,
}

impl Cover {
    pub fn of_rect(place: Rect, clip: &Rect) -> Cover {
        let seen = place.meet(clip);
        Cover { place, seen: if seen.is_empty() { Vec::new() } else { vec![seen] }, exact: true }
    }
}

/// Rows put together to rectangles while they are alike.
struct Rows {
    clip: Span,
    done: Vec<Rect>,
    last: Vec<Span>,
    /// Below the last row.
    bottom: i32,
}

impl Rows {
    /// Adds a row. False when there are too many rectangles.
    fn add(&mut self, y: i32, spans: &mut Vec<Span>) -> bool {
        for span in spans.iter_mut() {
            *span = (span.0.max(self.clip.0), span.1.min(self.clip.1));
        }
        spans.retain(|(from, to)| from < to);
        spans.sort_unstable();
        spans.dedup_by(|next, before| {
            let touches = next.0 <= before.1;
            if touches {
                before.1 = before.1.max(next.1);
            }
            touches
        });
        let repeats = self.bottom == y && self.last == *spans;
        self.bottom = y.saturating_add(1);
        if repeats {
            let from = self.done.len().saturating_sub(spans.len());
            self.done.iter_mut().skip(from).for_each(|rect| rect.height = rect.height.saturating_add(1));
            return true;
        }
        self.done.extend(spans.iter().map(|(from, to)| Rect::new(whole(*from), y, whole(to - from), 1)));
        self.last.clone_from(spans);
        self.done.len() <= MOST_SPANS
    }
}

/// A number that is 32 bits wide after all.
fn whole(value: i64) -> i32 {
    value.clamp(i64::from(i32::MIN), i64::from(i32::MAX)) as i32
}

/// A quotient rounded up. The divisor is above 0.
fn up(value: i128, by: i128) -> i128 {
    -(-value).div_euclid(by)
}

/// Where the border from `one` to `other` crosses the middle of a row: the
/// first pixel whose middle is not left of it.
fn crossing(one: Point, other: Point, y: i64) -> Option<i64> {
    let ((x1, y1), (x2, y2)) = if one.1 <= other.1 { (one, other) } else { (other, one) };
    if y < y1 || y >= y2 {
        return None;
    }
    let (rows, columns) = (i128::from(y2 - y1), i128::from(x2 - x1));
    let across = 2 * i128::from(x1) * rows + (2 * i128::from(y - y1) + 1) * columns - rows;
    i64::try_from(up(across, 2 * rows)).ok()
}

/// The pixels of a line in a row.
fn line(one: Point, other: Point, y: i64) -> Option<Span> {
    let ((x1, y1), (x2, y2)) = if one.1 <= other.1 { (one, other) } else { (other, one) };
    if y < y1 || y > y2 {
        return None;
    }
    let (rows, columns) = (i128::from(y2 - y1), i128::from((x2 - x1).abs()));
    if rows == 0 {
        return Some((x1.min(x2), x1.max(x2) + 1));
    }
    let down = i128::from(y - y1);
    let (from, to) = if columns <= rows {
        let at = (2 * down * columns + rows).div_euclid(2 * rows);
        (at, at)
    } else {
        let start = |row: i128| up((2 * row - 1) * columns, 2 * rows);
        (start(down).max(0), (start(down + 1) - 1).min(columns))
    };
    let (from, to) = (i64::try_from(from).ok()?, i64::try_from(to).ok()?);
    Some(if x2 >= x1 { (x1 + from, x1 + to + 1) } else { (x1 - to, x1 - from + 1) })
}

impl Round {
    /// The pixels of a row whose middle is inside.
    fn row(&self, y: i64) -> Option<Span> {
        if y < self.top || y >= self.top + self.height {
            return None;
        }
        let radius = |arc: i64, size: i64| arc.abs().min(size) as f64 / 2.0;
        let (across, down) = (radius(self.arc_width, self.width), radius(self.arc_height, self.height));
        // How far the middle of the row is from the nearer end.
        let from_end = (y - self.top).min(self.top + self.height - 1 - y) as f64 + 0.5;
        let inset = if from_end < down {
            let height = (down - from_end) / down;
            across - across * (1.0 - height * height).max(0.0).sqrt()
        } else {
            0.0
        };
        let cut = (inset - 0.5).ceil() as i64;
        let span = (self.left + cut, self.left + self.width - cut);
        (span.0 < span.1).then_some(span)
    }

    fn spans(&self, y: i64, spans: &mut Vec<Span>) {
        let Some((left, right)) = self.row(y) else { return };
        match self.part {
            Part::Whole => spans.push((left, right)),
            Part::Border => match (self.row(y - 1), self.row(y + 1)) {
                (Some(above), Some(below)) => {
                    let inner = ((left + 1).max(above.0).max(below.0), (right - 1).min(above.1).min(below.1));
                    if inner.0 < inner.1 { spans.extend([(left, inner.0), (inner.1, right)]) } else { spans.push((left, right)) }
                }
                (None, _) | (_, None) => spans.push((left, right)),
            },
        }
        if let Some(sector) = &self.sector {
            self.cut(sector, y, spans);
        }
    }

    /// Leaves what of a row is in a slice.
    fn cut(&self, sector: &Sector, y: i64, spans: &mut Vec<Span>) {
        let (across, down) = (self.width as f64 / 2.0, self.height as f64 / 2.0);
        let (middle_x, middle_y) = (self.left as f64 + across, self.top as f64 + down);
        let height = (middle_y - (y as f64 + 0.5)) / down;
        // The first pixel right of each edge of the slice.
        let border = |(x, y): (f64, f64)| if y == 0.0 { None } else { Some((middle_x + height * x / y * across - 0.5).ceil() as i64) };
        let mut ends = [border(sector.from), border(sector.to)];
        ends.sort_unstable();
        let mut inside = Vec::new();
        for (left, right) in spans.iter().copied() {
            let mut from = left;
            for end in ends.iter().flatten().copied().chain([right]) {
                let end = end.clamp(from, right);
                if from < end {
                    let middle = ((from + end - 1) / 2) as f64 + 0.5;
                    if sector.holds(((middle - middle_x) / across, height)) {
                        inside.push((from, end));
                    }
                }
                from = end;
            }
        }
        *spans = inside;
    }
}

impl Figure {
    /// The two corners of the box around it. The second is outside.
    fn around(&self) -> Option<(Point, Point)> {
        let around = |points: &[Point], more: i64| {
            let (first, rest) = points.split_first()?;
            let (mut low, mut high) = (*first, *first);
            for (x, y) in rest {
                low = (low.0.min(*x), low.1.min(*y));
                high = (high.0.max(*x), high.1.max(*y));
            }
            Some((low, (high.0 + more, high.1 + more)))
        };
        match self {
            Figure::Inside(points) => around(points, 0),
            Figure::Lines(points) => around(points, 1),
            Figure::Round(round) => Some(((round.left, round.top), (round.left + round.width, round.top + round.height))),
        }
    }

    fn corners(&self) -> usize {
        match self {
            Figure::Inside(points) | Figure::Lines(points) => points.len(),
            Figure::Round(_) => 4,
        }
    }

    /// The pixels of it in an area, and how much work it was to find them.
    /// `None` when none can be seen.
    pub fn cover(&self, clip: &Rect) -> Option<(Cover, usize)> {
        let ((left, top), (right, bottom)) = self.around()?;
        let place = Rect::between(whole(left), whole(top), whole(right), whole(bottom));
        // Not from `place`, whose size may not fit.
        let area = Rect::between(whole(left).max(clip.x), whole(top).max(clip.y), whole(right).min(clip.right()), whole(bottom).min(clip.bottom()));
        if area.is_empty() {
            return None;
        }
        let corners = self.corners();
        let rough = Cover { place, seen: vec![area], exact: false };
        if i64::from(area.height) > MOST_ROWS || corners > MOST_POINTS {
            return Some((rough, corners / 8));
        }
        let work = (area.height as usize).saturating_mul(corners) / 8;
        let mut rows = Rows { clip: (i64::from(area.x), i64::from(area.right())), done: Vec::new(), last: Vec::new(), bottom: area.y };
        let mut spans = Vec::new();
        let mut crossings = Vec::new();
        for y in area.y..area.bottom() {
            spans.clear();
            let row = i64::from(y);
            match self {
                Figure::Inside(points) => {
                    crossings.clear();
                    let next = points.iter().skip(1).chain(points.first());
                    crossings.extend(points.iter().zip(next).filter_map(|(one, other)| crossing(*one, *other, row)));
                    crossings.sort_unstable();
                    spans.extend(crossings.as_chunks::<2>().0.iter().map(|[from, to]| (*from, *to)));
                }
                Figure::Lines(points) => {
                    if let [only] = points.as_slice() {
                        spans.push((only.0, only.0 + 1));
                    }
                    spans.extend(points.iter().zip(points.iter().skip(1)).filter_map(|(one, other)| line(*one, *other, row)));
                }
                Figure::Round(round) => round.spans(row, &mut spans),
            }
            if !rows.add(y, &mut spans) {
                return Some((rough, work));
            }
        }
        if rows.done.is_empty() { None } else { Some((Cover { place, seen: rows.done, exact: true }, work)) }
    }
}

/// Whether a point is inside a polygon.
pub(crate) fn holds(points: &[Point], x: i64, y: i64) -> bool {
    let next = points.iter().skip(1).chain(points.first());
    let left = points.iter().zip(next).filter(|(one, other)| {
        let ((x1, y1), (x2, y2)) = if one.1 <= other.1 { (**one, **other) } else { (**other, **one) };
        let is_beside = y1 <= y && y < y2;
        is_beside && i128::from(x1) * i128::from(y2 - y1) + i128::from(y - y1) * i128::from(x2 - x1) <= i128::from(x) * i128::from(y2 - y1)
    });
    left.count() % 2 == 1
}

#[cfg(test)]
mod tests {
    use super::{Figure, MOST_POINTS, Part, Point, Round, Sector};
    use crate::record::Rect;

    const SCREEN: Rect = Rect { x: 0, y: 0, width: 1920, height: 1080 };

    /// The pixels of a small area, `#` for those covered, a row each.
    fn picture(figure: &Figure, width: i32, height: i32) -> Vec<String> {
        let seen = figure.cover(&SCREEN).map(|(cover, _)| cover.seen).unwrap_or_default();
        let row = |y| (0..width).map(|x| if seen.iter().any(|rect| !rect.meet(&Rect::new(x, y, 1, 1)).is_empty()) { '#' } else { '.' }).collect();
        (0..height).map(row).collect()
    }

    fn oval(size: i64, part: Part, sector: Option<Sector>) -> Figure {
        Figure::Round(Round { left: 0, top: 0, width: size, height: size, arc_width: size, arc_height: size, part, sector })
    }

    #[test]
    fn a_polygon_covers_the_pixels_whose_middle_is_inside() {
        let triangle = Figure::Inside(vec![(0, 0), (5, 0), (0, 5)]);
        assert_eq!(picture(&triangle, 5, 5), ["####.", "###..", "##...", "#....", "....."]);
        // What two parts of it share is outside.
        let crossed = Figure::Inside(vec![(0, 0), (6, 0), (6, 1), (0, 1), (0, 0), (2, 0), (2, 1), (0, 1)]);
        assert_eq!(picture(&crossed, 7, 2), ["..####.", "......."]);
    }

    #[test]
    fn a_line_has_a_pixel_for_each_step_of_its_longer_side() {
        assert_eq!(picture(&Figure::Lines(vec![(0, 0), (5, 2)]), 7, 3), ["##.....", "..##...", "....##."]);
        assert_eq!(picture(&Figure::Lines(vec![(5, 0), (0, 2)]), 7, 3), ["....##.", "..##...", "##....."]);
        assert_eq!(picture(&Figure::Lines(vec![(0, 0), (1, 3)]), 3, 4), ["#..", "#..", ".#.", ".#."]);
        assert_eq!(picture(&Figure::Lines(vec![(0, 0), (3, 0), (3, 2)]), 5, 3), ["####.", "...#.", "...#."]);
    }

    #[test]
    fn an_oval_its_border_and_its_slices() {
        assert_eq!(picture(&oval(4, Part::Whole, None), 4, 4), [".##.", "####", "####", ".##."]);
        assert_eq!(picture(&oval(6, Part::Border, None), 6, 6), [".####.", "#....#", "#....#", "#....#", "#....#", ".####."]);
        // From the right up to the top.
        assert_eq!(picture(&oval(4, Part::Whole, Sector::of(0, 90)), 4, 4), ["..#.", "..##", "....", "...."]);
        assert_eq!(picture(&oval(4, Part::Whole, Sector::of(90, -90)), 4, 4), ["..#.", "..##", "....", "...."]);
        assert_eq!(picture(&oval(4, Part::Whole, Sector::of(0, 270)), 4, 4), [".##.", "####", "##..", ".#.."]);
        assert_eq!(picture(&oval(4, Part::Whole, Sector::of(0, 0)), 4, 4), ["....", "....", "....", "...."]);
    }

    #[test]
    fn corners_are_cut_off_a_rounded_rectangle() {
        let round = Round { left: 0, top: 0, width: 8, height: 5, arc_width: 4, arc_height: 4, part: Part::Whole, sector: None };
        assert_eq!(picture(&Figure::Round(round), 8, 5), [".######.", "########", "########", "########", ".######."]);
        let border = Figure::Round(Round { part: Part::Border, ..round });
        assert_eq!(picture(&border, 8, 5), [".######.", "#......#", "#......#", "#......#", ".######."]);
    }

    #[test]
    fn a_huge_shape_costs_no_more_than_the_area_seen() {
        const FAR: i64 = 1 << 31;
        let (cover, work) = Figure::Inside(vec![(-FAR, -FAR), (FAR, -FAR), (FAR, FAR), (-FAR, FAR)]).cover(&SCREEN).expect("something seen");
        assert_eq!((cover.seen, cover.exact), (vec![SCREEN], true));
        assert!(work < 1_000, "{work}");
        let huge = Round { left: -FAR, top: -FAR, width: 2 * FAR, height: 2 * FAR, arc_width: 2 * FAR, arc_height: 2 * FAR, part: Part::Whole, sector: None };
        assert_eq!(Figure::Round(huge).cover(&SCREEN).map(|(cover, _)| cover.seen), Some(vec![SCREEN]));
        let zigzag: Vec<Point> = (0..=MOST_POINTS as i64).map(|at| (at % 100, at % 70)).collect();
        let (cover, _) = Figure::Inside(zigzag).cover(&SCREEN).expect("something seen");
        assert_eq!((cover.seen, cover.exact), (vec![Rect::new(0, 0, 99, 69)], false));
        assert!(Figure::Lines(vec![(-FAR, -5), (FAR, -3)]).cover(&SCREEN).is_none());
    }
}
