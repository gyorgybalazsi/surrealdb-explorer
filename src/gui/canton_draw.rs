//! Drawing the graph as a Canton event graph, in the style of alt-canton's
//! ledger explorer (`explorer-ui/src/main.rs` and `index.html`): each record a
//! card with a coloured bar, a bold title and a monospace subtitle; tree
//! relations running down the left of their column; other relations as curves
//! between the cards' nearer sides, going round any card in between; archived
//! contracts faded and struck through.

use std::collections::{HashMap, HashSet};

use iced::alignment;
use iced::widget::canvas::{Frame, LineDash, Path, Stroke, Text};
use iced::widget::text::Alignment;
use iced::{Color, Font, Point, Rectangle, Size, Vector};
use crate::canton::{self, NODE_H, NODE_W, NodeKind, Status};

use crate::gui::app::Selection;
use crate::gui::canvas::GraphView;
use crate::gui::model::Edge;

pub const BACKGROUND: Color = hex(0xf6f7f9);
const NODE_BG: Color = Color::WHITE;
const TEXT: Color = hex(0x1d2430);
const MUTED: Color = hex(0x687385);
const PANEL_LINE: Color = hex(0xdfe3e8);
const SELECTED: Color = hex(0x2f6fde);

const fn hex(rgb: u32) -> Color {
    Color::from_rgb8((rgb >> 16) as u8, (rgb >> 8) as u8, rgb as u8)
}

/// The colour of each kind of record, as in the explorer.
pub fn kind_color(kind: NodeKind) -> Color {
    match kind {
        NodeKind::Transaction => hex(0x4b5563),
        NodeKind::Created => hex(0x16a34a),
        NodeKind::Exercised => hex(0xd97706),
        NodeKind::Fetched => hex(0x0891b2),
        NodeKind::Reassignment => hex(0x7c3aed),
        NodeKind::Topology => hex(0x0d9488),
        NodeKind::Party => hex(0xdb2777),
        NodeKind::Other => hex(0x94a3b8),
    }
}

/// Colour and dash pattern of each relationship type, as in the explorer.
pub fn edge_style(kind: &str) -> (Color, &'static [f32]) {
    match kind {
        "ACTION" | "CONSEQUENCE" => (hex(0x9aa3af), &[]),
        "CONSUMES" => (hex(0xdc2626), &[]),
        "TARGET" => (hex(0x64748b), &[5.0, 4.0]),
        "ASSIGNS" | "UNASSIGNS" => (kind_color(NodeKind::Reassignment), &[6.0, 3.0]),
        "HOSTS" | "KEYS" => (kind_color(NodeKind::Topology), &[2.0, 3.0]),
        _ => (hex(0xc4c9d1), &[2.0, 3.0]),
    }
}

fn faded(c: Color, alpha: f32) -> Color {
    Color { a: c.a * alpha, ..c }
}

/// The card's top-left corner in graph space (positions are card centres).
fn corner(pos: Vector) -> (f32, f32) {
    (pos.x - NODE_W / 2.0, pos.y - NODE_H / 2.0)
}

/// Whether `point` (on screen) is on the card of record `i`.
pub fn on_card(view: &GraphView, bounds: Rectangle, i: usize, point: Point) -> bool {
    let g = view.camera.to_graph(bounds, point);
    let p = view.graph.nodes[i].pos;
    (g.x - p.x).abs() <= NODE_W / 2.0 && (g.y - p.y).abs() <= NODE_H / 2.0
}

/// Whether a relation is drawn as a tree branch: down the left of its column.
fn is_tree(kind: &str, (ax, _): (f32, f32), (bx, _): (f32, f32)) -> bool {
    matches!(kind, "ACTION" | "CONSEQUENCE") && (bx - ax).abs() < NODE_W
}

/// Which sides of the two cards a curved relation joins: `true` for the right
/// side. As the explorer's `edge_path`, the nearer sides.
fn sides((ax, _): (f32, f32), (bx, _): (f32, f32)) -> (bool, bool) {
    if bx >= ax + NODE_W {
        (true, false)
    } else if bx + NODE_W <= ax {
        (false, true)
    } else {
        (true, true)
    }
}

/// The path of each relation in graph space, `None` for one not drawn: the
/// points to draw through, ending at the tip. The graph's edges come first,
/// then its bridges (see `canton::bridges`), which are drawn as tree branches.
///
/// A tree relation runs down the left of its column and into its child's left
/// side; any other curves between the cards' nearer sides, or, when that
/// curve would run through an unrelated card and so look as if that card were
/// part of the relation, goes round it through a gap between rows of cards
/// (see `Lanes::detour`). Every relation
/// gets its own port on each side it touches, spread down the side in the
/// order of the cards at the other end (a tree branch on top), so that two
/// relations never meet a card at the same point or run along the same line,
/// and each arrow can be told apart.
pub fn routes(view: &GraphView) -> Vec<Option<Vec<Point>>> {
    let g = view.graph;
    let corners: Vec<(f32, f32)> = g.nodes.iter().map(|n| corner(n.pos)).collect();
    // Every relation as (from, to, kind, drawn).
    let shown = |i: usize| g.nodes[i].card.shown;
    let rels: Vec<(usize, usize, &str, bool)> = g
        .edges
        .iter()
        .map(|e| (e.from, e.to, e.kind.as_str(), edge_drawn(view, e)))
        .chain(g.bridges.iter().map(|&(a, b)| (a, b, "ACTION", shown(a) && shown(b))))
        .collect();
    // The relations at each side of each card: (node, right side) ->
    // (tree branch first, the other card's y, relation, at its end).
    let mut ports: HashMap<(usize, bool), Vec<(bool, f32, usize, bool)>> = HashMap::new();
    for (i, &(from, to, kind, drawn)) in rels.iter().enumerate() {
        if !drawn {
            continue;
        }
        let (a, b) = (corners[from], corners[to]);
        if is_tree(kind, a, b) {
            ports.entry((to, false)).or_default().push((false, a.1, i, true));
        } else {
            let (from_right, to_right) = sides(a, b);
            ports.entry((from, from_right)).or_default().push((true, b.1, i, false));
            ports.entry((to, to_right)).or_default().push((true, a.1, i, true));
        }
    }
    // The y of each relation's ends.
    let mut port_y: HashMap<(usize, bool), f32> = HashMap::new();
    for ((node, _), mut list) in ports {
        list.sort_by(|p, q| (p.0, p.1, p.2, p.3).partial_cmp(&(q.0, q.1, q.2, q.3)).unwrap_or(std::cmp::Ordering::Equal));
        let n = list.len() as f32;
        for (k, &(_, _, edge, at_end)) in list.iter().enumerate() {
            port_y.insert((edge, at_end), corners[node].1 + NODE_H * (k as f32 + 1.0) / (n + 1.0));
        }
    }
    // Tree branches first: they stay in their column, and the detours below
    // keep clear of them.
    let mut out: Vec<Option<Vec<Point>>> = vec![None; rels.len()];
    let mut trunks: Vec<Seg> = Vec::new();
    for (i, &(from, to, kind, drawn)) in rels.iter().enumerate() {
        let (a, b) = (corners[from], corners[to]);
        if drawn && is_tree(kind, a, b) {
            let x = a.0 + 10.0;
            let ey = port_y[&(i, true)];
            trunks.push(Seg { at: x, from: a.1 + NODE_H, to: ey });
            out[i] = Some(vec![Point::new(x, a.1 + NODE_H), Point::new(x, ey), Point::new(b.0, ey)]);
        }
    }
    let cards: Vec<(f32, f32)> = (0..g.nodes.len()).filter(|&i| shown(i)).map(|i| corners[i]).collect();
    let mut lanes = Lanes { cards: &cards, upright: trunks, across: Vec::new() };
    for (i, &(from, to, kind, drawn)) in rels.iter().enumerate() {
        let (a, b) = (corners[from], corners[to]);
        if !drawn || is_tree(kind, a, b) {
            continue;
        }
        let (sy, ey) = (port_y[&(i, false)], port_y[&(i, true)]);
        let (from_right, to_right) = sides(a, b);
        let sx = if from_right { a.0 + NODE_W } else { a.0 };
        let ex = if to_right { b.0 + NODE_W } else { b.0 };
        let (p0, p3) = (Point::new(sx, sy), Point::new(ex, ey));
        let bezier = curve(p0, p3, from_right, to_right);
        let (x0, x1, y0, y1) = bezier.iter().fold((f32::MAX, f32::MIN, f32::MAX, f32::MIN), |(x0, x1, y0, y1), p| {
            (x0.min(p.x), x1.max(p.x), y0.min(p.y), y1.max(p.y))
        });
        let blocked = cards.iter().any(|&c| {
            let near = c.0 < x1 && c.0 + NODE_W > x0 && c.1 < y1 && c.1 + NODE_H > y0;
            near && c != a && c != b && bezier.iter().any(|p| inside(c, *p))
        });
        out[i] = Some(if blocked { lanes.detour(p0, p3, from_right, to_right).unwrap_or(bezier) } else { bezier });
    }
    out
}

/// A straight line along one axis: at `at` across the other axis, from
/// `from` to `to` along it.
#[derive(Clone, Copy, Debug)]
struct Seg {
    at: f32,
    from: f32,
    to: f32,
}

impl Seg {
    /// Whether the two run side by side, nearer than `gap`.
    fn beside(&self, other: &Seg, gap: f32) -> bool {
        let (a0, a1) = (self.from.min(self.to), self.from.max(self.to));
        let (b0, b1) = (other.from.min(other.to), other.from.max(other.to));
        (self.at - other.at).abs() < gap && a0 < b1 && b0 < a1
    }
}

/// Whether `p` is on the card at corner `c`.
fn inside(c: (f32, f32), p: Point) -> bool {
    p.x > c.0 + 1.0 && p.x < c.0 + NODE_W - 1.0 && p.y > c.1 + 1.0 && p.y < c.1 + NODE_H - 1.0
}

/// How near (in graph units) a detour may run alongside a card or another line.
const CLEAR: f32 = 2.5;
const BESIDE: f32 = 5.0;

/// The space left for detours: the shown cards, and the lines already drawn
/// upright and across (tree trunks and earlier detours), so that no two run
/// along the same line.
struct Lanes<'a> {
    cards: &'a [(f32, f32)],
    upright: Vec<Seg>,
    across: Vec<Seg>,
}

impl Lanes<'_> {
    /// Whether an upright line keeps clear of `cards` and the lines taken.
    fn upright_free(&self, cards: &[(f32, f32)], s: Seg) -> bool {
        let (y0, y1) = (s.from.min(s.to), s.from.max(s.to));
        let hits = |&(cx, cy): &(f32, f32)| {
            s.at > cx - CLEAR && s.at < cx + NODE_W + CLEAR && y0 < cy + NODE_H + CLEAR && y1 > cy - CLEAR
        };
        !cards.iter().any(hits) && !self.upright.iter().any(|u| u.beside(&s, BESIDE))
    }

    /// Whether a line across keeps clear of `cards` and the lines taken.
    fn across_free(&self, cards: &[(f32, f32)], s: Seg) -> bool {
        let (x0, x1) = (s.from.min(s.to), s.from.max(s.to));
        let hits = |&(cx, cy): &(f32, f32)| {
            s.at > cy - CLEAR && s.at < cy + NODE_H + CLEAR && x0 < cx + NODE_W && x1 > cx
        };
        !cards.iter().any(hits) && !self.across.iter().any(|u| u.beside(&s, BESIDE))
    }

    /// A route from `p0` to `p3` that goes round the cards in between, when a
    /// curve would run through one and make it look part of the relation: out
    /// of the side, up or down into the gap between two rows of cards, along
    /// it, and back into the other card's side. Taken lanes are kept, so
    /// relations sharing a gap run side by side. `None` when no gap is free.
    fn detour(&mut self, p0: Point, p3: Point, from_right: bool, to_right: bool) -> Option<Vec<Point>> {
        const STUBS: [f32; 6] = [14.0, 20.0, 8.0, 26.0, 32.0, 38.0];
        const DEPTHS: [f32; 3] = [8.0, 4.0, 12.0];
        let (out_dir, in_dir) = (if from_right { 1.0 } else { -1.0 }, if to_right { 1.0 } else { -1.0 });
        let (lo, hi) = (p0.x.min(p3.x) - 40.0, p0.x.max(p3.x) + 40.0);
        // Only the cards above and below the way across can be in it.
        let near: Vec<(f32, f32)> = self.cards.iter().copied().filter(|&(cx, _)| cx < hi && cx + NODE_W > lo).collect();
        // The gaps by the least they add, nearest first.
        let least = |y: f32| (y - p0.y).abs() + (y - p3.y).abs();
        let mut gaps: Vec<f32> =
            near.iter().flat_map(|&(_, cy)| DEPTHS.iter().flat_map(move |d| [cy - d, cy + NODE_H + d])).collect();
        gaps.sort_by(|a, b| least(*a).total_cmp(&least(*b)).then(a.total_cmp(b)));
        gaps.dedup_by(|a, b| (*a - *b).abs() < 0.5);
        let mut best: Option<(f32, f32, f32, f32)> = None;
        for y in gaps {
            if best.is_some_and(|b| least(y) >= b.0) {
                break;
            }
            let stub = |x: f32, dir: f32, from: f32| {
                STUBS.iter().enumerate().find_map(|(k, s)| {
                    let at = x + dir * s;
                    self.upright_free(&near, Seg { at, from, to: y }).then_some((at, k as f32))
                })
            };
            let (Some((xo, ko)), Some((xi, ki))) = (stub(p0.x, out_dir, p0.y), stub(p3.x, in_dir, p3.y)) else {
                continue;
            };
            if !self.across_free(&near, Seg { at: y, from: xo, to: xi }) {
                continue;
            }
            let cost = least(y) + 4.0 * (ko + ki);
            if best.is_none_or(|b| cost < b.0) {
                best = Some((cost, y, xo, xi));
            }
        }
        let (_, y, xo, xi) = best?;
        self.upright.push(Seg { at: xo, from: p0.y, to: y });
        self.upright.push(Seg { at: xi, from: y, to: p3.y });
        self.across.push(Seg { at: y, from: xo, to: xi });
        let corners = [p0, Point::new(xo, p0.y), Point::new(xo, y), Point::new(xi, y), Point::new(xi, p3.y), p3];
        Some(rounded(&corners, 6.0))
    }
}

/// The polyline through `pts`, its inner corners rounded off with radius `r`
/// (less where a leg is too short).
fn rounded(pts: &[Point], r: f32) -> Vec<Point> {
    let len = |v: Vector| (v.x * v.x + v.y * v.y).sqrt();
    let mut out = vec![pts[0]];
    for w in pts.windows(3) {
        let (a, b, c) = (w[0], w[1], w[2]);
        let (la, lc) = (len(b - a), len(c - b));
        let k = r.min(la / 2.0).min(lc / 2.0);
        if k < 0.5 {
            out.push(b);
            continue;
        }
        let (u, v) = (b + (a - b) * (k / la), b + (c - b) * (k / lc));
        for i in 0..=6 {
            let t = i as f32 / 6.0;
            let s = 1.0 - t;
            out.push(Point::new(s * s * u.x + 2.0 * s * t * b.x + t * t * v.x, s * s * u.y + 2.0 * s * t * b.y + t * t * v.y));
        }
    }
    out.push(pts[pts.len() - 1]);
    out
}

/// A cubic Bézier from `p0` to `p3`, sampled, leaving and entering each card
/// square to its side.
fn curve(p0: Point, p3: Point, from_right: bool, to_right: bool) -> Vec<Point> {
    let bend = ((p3.x - p0.x).abs() / 2.0).max(40.0);
    let c1 = if from_right { p0.x + bend } else { p0.x - bend };
    let c2 = if to_right { p3.x + bend } else { p3.x - bend };
    let (p1, p2) = (Point::new(c1, p0.y), Point::new(c2, p3.y));
    (0..=24)
        .map(|i| {
            let t = i as f32 / 24.0;
            let u = 1.0 - t;
            let (a, b, c, d) = (u * u * u, 3.0 * u * u * t, 3.0 * u * t * t, t * t * t);
            Point::new(a * p0.x + b * p1.x + c * p2.x + d * p3.x, a * p0.y + b * p1.y + c * p2.y + d * p3.y)
        })
        .collect()
}

fn to_screen(view: &GraphView, bounds: Rectangle, pts: &[Point]) -> Vec<Point> {
    pts.iter().map(|p| view.camera.to_screen(bounds, Vector::new(p.x, p.y))).collect()
}

/// Whether a relation's two records are both on screen.
pub fn edge_drawn(view: &GraphView, e: &Edge) -> bool {
    view.graph.nodes[e.from].card.shown && view.graph.nodes[e.to].card.shown
}

/// The drawn relation passing within a few pixels of `point`.
pub fn edge_at(view: &GraphView, bounds: Rectangle, point: Point) -> Option<usize> {
    let edges = view.graph.edges.len();
    routes(view).into_iter().take(edges).enumerate().find_map(|(i, pts)| {
        let pts = to_screen(view, bounds, &pts?);
        pts.windows(2).any(|w| super::canvas::distance_to_segment(point, w[0], w[1]) <= 5.0).then_some(i)
    })
}

/// How strongly record `i`'s card is drawn, from 0 to 1: dimmed when
/// another record is hovered or selected and `i` isn't next to it, and
/// faded when it is an archived (consumed) contract.
pub(super) fn card_alpha(lit: Option<&HashSet<usize>>, i: usize, status: Option<Status>) -> f32 {
    let mut alpha: f32 = 1.0;
    if lit.is_some_and(|set| !set.contains(&i)) {
        alpha *= 0.35;
    }
    if status == Some(Status::Archived) {
        alpha *= 0.5;
    }
    alpha
}

/// Draws the whole graph. `lit` are the records to emphasise (a hovered or
/// selected record and its neighbours); the rest are dimmed.
pub fn draw(view: &GraphView, frame: &mut Frame, bounds: Rectangle, lit: Option<&HashSet<usize>>) {
    frame.fill_rectangle(Point::ORIGIN, bounds.size(), BACKGROUND);
    super::canvas::draw_grid(frame, bounds, view.camera);
    let s = view.camera.scale;
    let g = view.graph;

    for (name, at) in &g.bands {
        let p = view.camera.to_screen(bounds, *at + Vector::new(0.0, 16.0));
        frame.fill_text(Text {
            content: name.clone(),
            position: p,
            color: MUTED,
            size: (12.0 * s).into(),
            font: bold(),
            align_y: alignment::Vertical::Bottom,
            ..Text::default()
        });
    }

    let routes = routes(view);
    for (i, e) in g.edges.iter().enumerate() {
        let Some(route) = &routes[i] else {
            continue;
        };
        let touches = |set: &HashSet<usize>| set.contains(&e.from) && set.contains(&e.to);
        let focus = view.hover.or(match view.selection {
            Some(Selection::Node(n)) => Some(n),
            _ => None,
        });
        let lit_edge = focus.is_some_and(|f| e.from == f || e.to == f) && lit.is_some_and(touches);
        let selected = view.selection == Some(Selection::Edge(i));
        let (color, dash) = edge_style(&e.kind);
        let (alpha, width) = match () {
            _ if selected => (1.0, 3.0),
            _ if lit_edge => (1.0, 2.4),
            _ if focus.is_some() => (0.15, 1.4),
            _ => (0.85, 1.4),
        };
        let color = if selected { SELECTED } else { faded(color, alpha) };
        let pts = to_screen(view, bounds, route);
        let path = Path::new(|b| {
            b.move_to(pts[0]);
            for p in &pts[1..] {
                b.line_to(*p);
            }
        });
        let dash: Vec<f32> = dash.iter().map(|d| d * s).collect();
        frame.stroke(
            &path,
            Stroke {
                line_dash: LineDash { segments: &dash, offset: 0 },
                ..Stroke::default().with_color(color).with_width(width * s.clamp(0.6, 1.5))
            },
        );
        arrowhead(frame, &pts, color, s);
    }

    // Branches past filtered-out events: dotted, as the events between are hidden.
    for (k, &(a, b)) in g.bridges.iter().enumerate() {
        let Some(route) = &routes[g.edges.len() + k] else {
            continue;
        };
        let focus = view.hover.or(match view.selection {
            Some(Selection::Node(n)) => Some(n),
            _ => None,
        });
        let alpha = match focus {
            Some(f) if f == a || f == b => 1.0,
            Some(_) => 0.15,
            None => 0.85,
        };
        let color = faded(edge_style("ACTION").0, alpha);
        let pts = to_screen(view, bounds, route);
        let path = Path::new(|p| {
            p.move_to(pts[0]);
            for q in &pts[1..] {
                p.line_to(*q);
            }
        });
        let dash = [3.0 * s, 3.0 * s];
        frame.stroke(
            &path,
            Stroke {
                line_dash: LineDash { segments: &dash, offset: 0 },
                ..Stroke::default().with_color(color).with_width(1.4 * s.clamp(0.6, 1.5))
            },
        );
        arrowhead(frame, &pts, color, s);
    }

    for (i, n) in g.nodes.iter().enumerate() {
        if !n.card.shown {
            continue;
        }
        let (x, y) = corner(n.pos);
        let p = view.camera.to_screen(bounds, Vector::new(x, y));
        let size = Size::new(NODE_W * s, NODE_H * s);
        let color = kind_color(n.kind);
        let selected = view.selection == Some(Selection::Node(i));
        let hovered = view.hover == Some(i);
        let alpha = card_alpha(lit, i, n.card.status);
        let archived = n.card.status == Some(Status::Archived);
        let card = Path::rounded_rectangle(p, size, (8.0 * s).into());
        // A soft shadow, stronger under the hovered card.
        let lift = if hovered || selected { 2.0 } else { 1.0 };
        for (grow, a) in [(0.0, 0.07), (2.0 * s, 0.035)] {
            let shadow = Path::rounded_rectangle(
                p + Vector::new(-grow, (1.5 * lift - grow * 0.5) * s.max(0.5)),
                Size::new(size.width + 2.0 * grow, size.height + 2.0 * grow),
                ((8.0 + grow) * s).into(),
            );
            frame.fill(&shadow, Color { a: a * lift * alpha, ..Color::BLACK });
        }
        // A light tint of the kind's colour, so kinds read at a glance.
        let tint = Color {
            r: 1.0 + (color.r - 1.0) * 0.07,
            g: 1.0 + (color.g - 1.0) * 0.07,
            b: 1.0 + (color.b - 1.0) * 0.07,
            a: 1.0,
        };
        frame.fill(&card, faded(if archived { NODE_BG } else { tint }, alpha.max(0.9)));
        let mut outline = Stroke::default()
            .with_color(faded(if selected { SELECTED } else { color }, alpha))
            .with_width(if selected { 2.5 } else if hovered { 2.0 } else { 1.0 });
        if n.card.status == Some(Status::InTransit) {
            outline.line_dash = LineDash { segments: &[5.0, 3.0], offset: 0 };
        }
        frame.stroke(&card, outline);
        frame.fill(&Path::rounded_rectangle(p, Size::new(6.0 * s, size.height), (3.0 * s).into()), faded(color, alpha));

        if s < 0.3 {
            continue;
        }
        let title = canton::ellipsize(&n.card.title, 20);
        let title_size = 12.0 * s;
        let title_at = p + Vector::new(13.0 * s, 18.5 * s);
        frame.fill_text(Text {
            content: title.clone(),
            position: title_at,
            color: faded(TEXT, alpha),
            size: title_size.into(),
            font: bold(),
            align_y: alignment::Vertical::Bottom,
            ..Text::default()
        });
        if archived {
            // Struck through, as the explorer's `text-decoration: line-through`.
            let width = title.chars().count() as f32 * title_size * 0.5;
            let y = title_at.y - title_size * 0.55;
            frame.stroke(
                &Path::line(Point::new(title_at.x, y), Point::new(title_at.x + width, y)),
                Stroke::default().with_color(faded(TEXT, alpha)).with_width(1.0),
            );
        }
        frame.fill_text(Text {
            content: canton::ellipsize(&n.card.subtitle, 24),
            position: p + Vector::new(13.0 * s, 33.5 * s),
            color: faded(MUTED, alpha),
            size: (11.0 * s).into(),
            font: Font::MONOSPACE,
            align_y: alignment::Vertical::Bottom,
            ..Text::default()
        });
    }

    legend(frame, bounds, g);
}

/// An arrowhead at the end of `pts` (on screen), along the last segment.
fn arrowhead(frame: &mut Frame, pts: &[Point], color: Color, s: f32) {
    let (tip, before) = (pts[pts.len() - 1], pts[pts.len() - 2]);
    let d = tip - before;
    let len = (d.x * d.x + d.y * d.y).sqrt();
    if len > 0.01 {
        let dir = d * (1.0 / len);
        let normal = Vector::new(-dir.y, dir.x);
        let size = 7.0 * s.clamp(0.6, 1.5);
        let head = Path::new(|b| {
            b.move_to(tip);
            b.line_to(tip - dir * size + normal * (size * 0.5));
            b.line_to(tip - dir * size - normal * (size * 0.5));
            b.close();
        });
        frame.fill(&head, color);
    }
}

fn bold() -> Font {
    Font { weight: iced::font::Weight::Semibold, ..Font::default() }
}

/// The key at the bottom left, as the explorer's legend.
/// Only lists the kinds of records and relations the graph has.
fn legend(frame: &mut Frame, bounds: Rectangle, g: &crate::gui::model::Graph) {
    let mut items: Vec<(Color, &str, Option<&'static [f32]>)> = NodeKind::ALL
        .iter()
        .filter(|&&k| g.nodes.iter().any(|n| n.card.shown && n.kind == k))
        .map(|&k| (kind_color(k), k.name(), None))
        .collect();
    if g.edges.iter().any(|e| e.kind == "CONSUMES") {
        items.push((edge_style("CONSUMES").0, "consumes", Some(&[])));
    }
    if g.edges.iter().any(|e| e.kind == "TARGET") {
        items.push((edge_style("TARGET").0, "target", Some(&[4.0, 3.0])));
    }
    if !g.bridges.is_empty() {
        items.push((edge_style("ACTION").0, "via hidden events", Some(&[2.0, 2.0])));
    }
    if items.is_empty() {
        return;
    }
    let char_w = 11.0 * 0.6;
    let widths: Vec<f32> = items.iter().map(|(_, name, _)| 18.0 + name.len() as f32 * char_w + 10.0).collect();
    let total: f32 = widths.iter().sum::<f32>() + 10.0;
    let origin = Point::new(10.0, bounds.height - 34.0);
    frame.fill(&Path::rounded_rectangle(origin, Size::new(total, 24.0), 8.0.into()), Color::WHITE);
    frame.stroke(
        &Path::rounded_rectangle(origin, Size::new(total, 24.0), 8.0.into()),
        Stroke::default().with_color(PANEL_LINE).with_width(1.0),
    );
    let mut x = origin.x + 9.0;
    let mid = origin.y + 12.0;
    for ((color, name, line), w) in items.into_iter().zip(widths) {
        match line {
            None => frame.fill(&Path::circle(Point::new(x + 4.0, mid), 4.0), color),
            Some(dash) => frame.stroke(
                &Path::line(Point::new(x - 2.0, mid), Point::new(x + 12.0, mid)),
                Stroke { line_dash: LineDash { segments: dash, offset: 0 }, ..Stroke::default().with_color(color).with_width(2.0) },
            ),
        }
        frame.fill_text(Text {
            content: name.to_string(),
            position: Point::new(x + 15.0, mid),
            color: MUTED,
            size: 11.0.into(),
            align_x: Alignment::Left,
            align_y: alignment::Vertical::Center,
            ..Text::default()
        });
        x += w;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Three cards on one row, as transactions 8, 14 and 17's first events:
    /// a relation from the right one to the left one must not run through
    /// the middle one, and two such relations take separate lanes.
    #[test]
    fn detours_round_a_card_in_between() {
        let cards = [(0.0, 100.0), (300.0, 100.0), (600.0, 100.0)];
        let (p0, p3) = (Point::new(600.0, 115.0), Point::new(NODE_W, 115.0));
        let bezier = curve(p0, p3, false, true);
        assert!(bezier.iter().any(|p| inside(cards[1], *p)), "the plain curve crosses the middle card");
        let mut lanes = Lanes { cards: &cards, upright: Vec::new(), across: Vec::new() };
        let first = lanes.detour(p0, p3, false, true).expect("a gap above or below is free");
        let second = lanes.detour(Point::new(600.0, 125.0), Point::new(NODE_W, 125.0), false, true).expect("a second lane");
        for route in [&first, &second] {
            assert!(!route.iter().any(|p| cards.iter().any(|&c| inside(c, *p))), "{route:?}");
        }
        // The y of the leg along the gap: the farthest from the cards' middle.
        let lane = |r: &[Point]| r.iter().map(|p| p.y).max_by(|a, b| (a - 120.0).abs().total_cmp(&(b - 120.0).abs())).unwrap();
        assert!((lane(&first) - lane(&second)).abs() >= BESIDE, "{} vs {}", lane(&first), lane(&second));
        assert_eq!(first.first(), Some(&p0));
        assert_eq!(first.last(), Some(&p3));
    }
}
