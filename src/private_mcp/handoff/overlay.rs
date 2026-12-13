//! Render the control only into the final host framebuffer.
#[path = "../../bin/computer-use-linux-indicator/font.rs"]
mod font;
use super::super::SIZE;
use anyhow::{Context, Result};
use tiny_skia::{Color, FillRule, Paint, PathBuilder, Pixmap, Transform};

const WIDTH: i16 = 178;
const HEIGHT: i16 = 46;
const LEFT: i16 = (SIZE.0 - WIDTH) / 2;
const TOP: i16 = SIZE.1 - HEIGHT - 24;

pub(super) fn hit(x: i16, y: i16) -> bool {
    let r = HEIGHT / 2;
    let dx = i32::from(x - x.clamp(LEFT + r, LEFT + WIDTH - r));
    let dy = i32::from(y - TOP - r);
    dx * dx + dy * dy <= i32::from(r).pow(2)
}

pub(super) struct Overlay([Pixmap; 4]);
impl Overlay {
    pub fn new() -> Result<Self> {
        let fonts =
            font::Fonts::load().context("Could not load a sans-serif font with fc-match")?;
        let render = |human, hover| {
            let mut map = Pixmap::new(WIDTH as u32, HEIGHT as u32).unwrap();
            let mut paint = Paint {
                anti_alias: true,
                ..Default::default()
            };
            let w = WIDTH as f32;
            let h = HEIGHT as f32;
            let mut pill = |pad: f32, color: Color| {
                let r = h / 2. - pad;
                let mut path = PathBuilder::new();
                path.push_circle(h / 2., h / 2., r);
                path.push_circle(w - h / 2., h / 2., r);
                path.push_rect(tiny_skia::Rect::from_xywh(h / 2., pad, w - h, 2. * r).unwrap());
                paint.set_color(color);
                map.fill_path(
                    &path.finish().unwrap(),
                    &paint,
                    FillRule::Winding,
                    Transform::identity(),
                    None,
                );
            };
            pill(0., Color::from_rgba8(255, 255, 255, 180));
            let bg = match (human, hover) {
                (false, false) => [26, 31, 42],
                (false, true) => [48, 57, 75],
                (true, false) => [31, 84, 183],
                (true, true) => [43, 102, 212],
            };
            pill(1.3, Color::from_rgba8(bg[0], bg[1], bg[2], 250));
            let text = if human {
                "Return Control"
            } else {
                "Take Control"
            };
            let face = if hover {
                &fonts.semibold
            } else {
                &fonts.regular
            };
            let size = 16.;
            let (ascent, height) = font::line_metrics(face, size);
            font::draw(
                &mut map,
                face,
                size,
                (
                    (w - font::measure(face, size, text)) / 2.,
                    (h - height) / 2. + ascent,
                ),
                text,
                Color::WHITE,
            );
            map
        };
        Ok(Self([
            render(false, false),
            render(false, true),
            render(true, false),
            render(true, true),
        ]))
    }

    pub fn draw(&self, out: &mut [u32], human: bool, hover: bool, opacity: f32) {
        if opacity <= 0. {
            return;
        }
        let image = &self.0[human as usize * 2 + hover as usize];
        for (y, row) in image
            .pixels()
            .as_chunks::<{ WIDTH as usize }>()
            .0
            .iter()
            .enumerate()
        {
            let offset = (TOP as usize + y) * SIZE.0 as usize + LEFT as usize;
            for (dst, p) in out[offset..].iter_mut().zip(row) {
                let keep = 1. - opacity * f32::from(p.alpha()) / 255.;
                let blend = |c: u8, shift: u32| {
                    ((opacity * f32::from(c) + keep * ((*dst >> shift) & 255u32) as f32).round()
                        as u32)
                        .min(255)
                        << shift
                };
                *dst = blend(p.red(), 16) | blend(p.green(), 8) | blend(p.blue(), 0);
            }
        }
    }
}
