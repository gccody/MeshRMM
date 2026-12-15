//! Draws egui's triangles on the CPU, into the 0RGB pixels softbuffer shows,
//! so the session helper's windows need no GPU and no graphics library.
//! egui's colors and textures are premultiplied sRGB, blended as they are,
//! as egui's own renderers do on a gamma framebuffer.
use std::collections::HashMap;

use egui::epaint::textures::TexturesDelta;
use egui::epaint::{ClippedPrimitive, ImageDelta, Primitive, TextureId, Vertex};
use egui::{Color32, TextureFilter};

/// A texture egui uploaded.
struct Texture {
    width: usize,
    height: usize,
    pixels: Vec<Color32>,
    linear: bool,
}

impl Texture {
    /// The texel at `(u, v)`, in premultiplied sRGB from 0 to 255.
    fn sample(&self, u: f32, v: f32) -> [f32; 4] {
        let texel = |x: usize, y: usize| {
            let pixel = self.pixels[y * self.width + x];
            [
                f32::from(pixel.r()),
                f32::from(pixel.g()),
                f32::from(pixel.b()),
                f32::from(pixel.a()),
            ]
        };
        let (width, height) = (self.width as f32, self.height as f32);
        if !self.linear {
            let x = ((u * width) as isize).clamp(0, self.width as isize - 1) as usize;
            let y = ((v * height) as isize).clamp(0, self.height as isize - 1) as usize;
            return texel(x, y);
        }
        let (x, y) = (u * width - 0.5, v * height - 0.5);
        let (x0, y0) = (x.floor(), y.floor());
        let (fx, fy) = (x - x0, y - y0);
        let column = |x: f32| (x as isize).clamp(0, self.width as isize - 1) as usize;
        let row = |y: f32| (y as isize).clamp(0, self.height as isize - 1) as usize;
        let (left, right, top, bottom) = (column(x0), column(x0 + 1.0), row(y0), row(y0 + 1.0));
        let (a, b, c, d) = (
            texel(left, top),
            texel(right, top),
            texel(left, bottom),
            texel(right, bottom),
        );
        std::array::from_fn(|i| {
            let upper = a[i] + (b[i] - a[i]) * fx;
            let lower = c[i] + (d[i] - c[i]) * fx;
            upper + (lower - upper) * fy
        })
    }
}

/// The textures egui uploaded to a window, such as its font atlas.
#[derive(Default)]
pub(super) struct Textures(HashMap<TextureId, Texture>);

impl Textures {
    /// Adds and changes textures as a frame's output says.
    pub(super) fn set(&mut self, delta: &mut TexturesDelta) {
        for (id, deltas) in delta.set.drain() {
            for image in &deltas {
                self.apply(id, image);
            }
        }
    }

    /// Forgets the textures a frame's output freed, after it is drawn.
    pub(super) fn free(&mut self, delta: &mut TexturesDelta) {
        for id in delta.free.drain() {
            self.0.remove(&id);
        }
    }

    fn apply(&mut self, id: TextureId, delta: &ImageDelta) {
        let egui::ImageData::Color(image) = &delta.image;
        let [width, height] = image.size;
        let linear = delta.options.magnification == TextureFilter::Linear;
        match delta.pos {
            None => {
                self.0.insert(
                    id,
                    Texture {
                        width,
                        height,
                        pixels: image.pixels.clone(),
                        linear,
                    },
                );
            }
            Some([left, top]) => {
                let Some(texture) = self.0.get_mut(&id) else {
                    return;
                };
                texture.linear = linear;
                for y in 0..height.min(texture.height.saturating_sub(top)) {
                    let columns = width.min(texture.width.saturating_sub(left));
                    let start = (top + y) * texture.width + left;
                    texture.pixels[start..start + columns]
                        .copy_from_slice(&image.pixels[y * width..y * width + columns]);
                }
            }
        }
    }
}

/// A frame's pixels, as 0RGB words, row by row.
pub(super) struct Target<'a> {
    pub(super) pixels: &'a mut [u32],
    pub(super) width: usize,
    pub(super) height: usize,
}

/// Fills `target` with `background` and draws `primitives` over it.
pub(super) fn paint(
    target: &mut Target<'_>,
    background: Color32,
    pixels_per_point: f32,
    primitives: &[ClippedPrimitive],
    textures: &Textures,
) {
    let fill = u32::from_be_bytes([0, background.r(), background.g(), background.b()]);
    target.pixels.fill(fill);
    for primitive in primitives {
        let Primitive::Mesh(mesh) = &primitive.primitive else {
            continue;
        };
        let Some(texture) = textures.0.get(&mesh.texture_id) else {
            continue;
        };
        let clip = primitive.clip_rect;
        let to_pixel = |value: f32, limit: usize| {
            (value * pixels_per_point).round().clamp(0.0, limit as f32) as usize
        };
        let clip = Clip {
            left: to_pixel(clip.min.x, target.width),
            top: to_pixel(clip.min.y, target.height),
            right: to_pixel(clip.max.x, target.width),
            bottom: to_pixel(clip.max.y, target.height),
        };
        if clip.left >= clip.right || clip.top >= clip.bottom {
            continue;
        }
        for triangle in mesh.indices.chunks_exact(3) {
            let vertex = |index: u32| mesh.vertices.get(index as usize);
            if let (Some(a), Some(b), Some(c)) = (
                vertex(triangle[0]),
                vertex(triangle[1]),
                vertex(triangle[2]),
            ) {
                draw_triangle(target, &clip, pixels_per_point, [a, b, c], texture);
            }
        }
    }
}

/// The pixels a mesh may draw on: columns `left..right`, rows `top..bottom`.
struct Clip {
    left: usize,
    top: usize,
    right: usize,
    bottom: usize,
}

type Point = (f32, f32);

/// Twice the signed area of `a`, `b`, `c`: positive when they turn clockwise
/// on the screen, whose y axis points down.
fn edge(a: Point, b: Point, c: Point) -> f32 {
    (b.0 - a.0) * (c.1 - a.1) - (b.1 - a.1) * (c.0 - a.0)
}

/// Whether the edge from `a` to `b` of a clockwise triangle is a top or
/// left edge, which owns the pixels centred exactly on it. Two triangles that
/// share an edge then never both draw a pixel, which would show translucent
/// shapes' diagonals.
fn owns_its_pixels(a: Point, b: Point) -> bool {
    (a.1 == b.1 && b.0 > a.0) || b.1 < a.1
}

fn color(vertex: &Vertex) -> [f32; 4] {
    let color = vertex.color;
    [
        f32::from(color.r()),
        f32::from(color.g()),
        f32::from(color.b()),
        f32::from(color.a()),
    ]
}

fn draw_triangle(
    target: &mut Target<'_>,
    clip: &Clip,
    pixels_per_point: f32,
    vertices: [&Vertex; 3],
    texture: &Texture,
) {
    let position = |vertex: &Vertex| {
        (
            vertex.pos.x * pixels_per_point,
            vertex.pos.y * pixels_per_point,
        )
    };
    let [mut a, mut b, c] = vertices;
    let mut area = edge(position(a), position(b), position(c));
    if area.abs() < f32::EPSILON {
        return;
    }
    if area < 0.0 {
        std::mem::swap(&mut a, &mut b);
        area = -area;
    }
    let (pa, pb, pc) = (position(a), position(b), position(c));
    let low = |values: [f32; 3], floor: usize| {
        (values
            .into_iter()
            .fold(f32::INFINITY, f32::min)
            .floor()
            .max(0.0) as usize)
            .max(floor)
    };
    let high = |values: [f32; 3], ceiling: usize| {
        (values
            .into_iter()
            .fold(f32::NEG_INFINITY, f32::max)
            .ceil()
            .max(0.0) as usize)
            .min(ceiling)
    };
    let (left, right) = (
        low([pa.0, pb.0, pc.0], clip.left),
        high([pa.0, pb.0, pc.0], clip.right),
    );
    let (top, bottom) = (
        low([pa.1, pb.1, pc.1], clip.top),
        high([pa.1, pb.1, pc.1], clip.bottom),
    );
    if left >= right || top >= bottom {
        return;
    }
    let owns = [
        owns_its_pixels(pb, pc),
        owns_its_pixels(pc, pa),
        owns_its_pixels(pa, pb),
    ];
    let colors = [color(a), color(b), color(c)];
    let uvs = [a.uv, b.uv, c.uv];
    // Most of egui's triangles have one color and one texel, such as fills;
    // those are worked out once.
    let uniform =
        (colors[0] == colors[1] && colors[1] == colors[2] && uvs[0] == uvs[1] && uvs[1] == uvs[2])
            .then(|| modulate(colors[0], texture.sample(uvs[0].x, uvs[0].y)));
    for y in top..bottom {
        let row = &mut target.pixels[y * target.width..(y + 1) * target.width];
        let center_y = y as f32 + 0.5;
        for (x, pixel) in row.iter_mut().enumerate().take(right).skip(left) {
            let point = (x as f32 + 0.5, center_y);
            let weights = [
                edge(pb, pc, point),
                edge(pc, pa, point),
                edge(pa, pb, point),
            ];
            if weights
                .iter()
                .zip(owns)
                .any(|(&weight, owns)| weight < 0.0 || (weight == 0.0 && !owns))
            {
                continue;
            }
            let source = match uniform {
                Some(source) => source,
                None => {
                    let [wa, wb, wc] = weights.map(|weight| weight / area);
                    let color: [f32; 4] = std::array::from_fn(|i| {
                        colors[0][i] * wa + colors[1][i] * wb + colors[2][i] * wc
                    });
                    let u = uvs[0].x * wa + uvs[1].x * wb + uvs[2].x * wc;
                    let v = uvs[0].y * wa + uvs[1].y * wb + uvs[2].y * wc;
                    modulate(color, texture.sample(u, v))
                }
            };
            *pixel = blend(*pixel, source);
        }
    }
}

/// A vertex color times a texel, both premultiplied.
fn modulate(color: [f32; 4], texel: [f32; 4]) -> [f32; 4] {
    std::array::from_fn(|i| color[i] * texel[i] / 255.0)
}

/// Draws premultiplied `source` over the 0RGB pixel `under`.
fn blend(under: u32, source: [f32; 4]) -> u32 {
    let keep = 1.0 - source[3] / 255.0;
    let [_, red, green, blue] = under.to_be_bytes();
    let channel =
        |under: u8, source: f32| (source + f32::from(under) * keep).round().clamp(0.0, 255.0) as u8;
    u32::from_be_bytes([
        0,
        channel(red, source[0]),
        channel(green, source[1]),
        channel(blue, source[2]),
    ])
}

#[cfg(test)]
mod tests {
    use super::*;
    use egui::epaint::Mesh;
    use egui::{ColorImage, Pos2, Rect, TextureOptions, pos2};

    const BACKGROUND: Color32 = Color32::from_rgb(10, 20, 30);

    fn white_texture() -> Textures {
        let mut textures = Textures::default();
        textures.apply(
            TextureId::default(),
            &ImageDelta::full(
                ColorImage::new([1, 1], vec![Color32::WHITE]),
                TextureOptions::LINEAR,
            ),
        );
        textures
    }

    fn rect(rect: Rect, color: Color32) -> ClippedPrimitive {
        let mut mesh = Mesh::default();
        mesh.add_colored_rect(rect, color);
        ClippedPrimitive {
            clip_rect: Rect::EVERYTHING,
            primitive: Primitive::Mesh(mesh),
        }
    }

    fn draw(
        width: usize,
        height: usize,
        pixels_per_point: f32,
        primitives: &[ClippedPrimitive],
        textures: &Textures,
    ) -> Vec<u32> {
        let mut pixels = vec![0; width * height];
        paint(
            &mut Target {
                pixels: &mut pixels,
                width,
                height,
            },
            BACKGROUND,
            pixels_per_point,
            primitives,
            textures,
        );
        pixels
    }

    fn rgb(color: Color32) -> u32 {
        u32::from_be_bytes([0, color.r(), color.g(), color.b()])
    }

    #[test]
    fn a_rect_fills_exactly_its_pixels() {
        let primitives = [rect(
            Rect::from_min_max(pos2(2.0, 1.0), pos2(6.0, 4.0)),
            Color32::RED,
        )];
        let pixels = draw(8, 6, 1.0, &primitives, &white_texture());
        for y in 0..6 {
            for x in 0..8 {
                let inside = (2..6).contains(&x) && (1..4).contains(&y);
                let expected = if inside { Color32::RED } else { BACKGROUND };
                assert_eq!(pixels[y * 8 + x], rgb(expected), "pixel {x}, {y}");
            }
        }
    }

    #[test]
    fn translucent_shapes_blend_once_along_shared_edges() {
        // Half-transparent white, premultiplied, over the background: every
        // pixel of the rect is the same, its diagonal too.
        let half = Color32::from_rgba_premultiplied(128, 128, 128, 128);
        let primitives = [rect(Rect::from_min_max(Pos2::ZERO, pos2(8.0, 8.0)), half)];
        let pixels = draw(8, 8, 1.0, &primitives, &white_texture());
        let expected = blend(rgb(BACKGROUND), [128.0, 128.0, 128.0, 128.0]);
        assert!(pixels.iter().all(|&pixel| pixel == expected));
        assert_eq!(expected, u32::from_be_bytes([0, 133, 138, 143]));
    }

    #[test]
    fn points_scale_to_pixels_and_the_clip_rect_cuts() {
        let mut clipped = rect(
            Rect::from_min_max(Pos2::ZERO, pos2(4.0, 4.0)),
            Color32::GREEN,
        );
        clipped.clip_rect = Rect::from_min_max(Pos2::ZERO, pos2(2.0, 4.0));
        let pixels = draw(8, 8, 2.0, &[clipped], &white_texture());
        let green = (0..8)
            .flat_map(|y| (0..8).map(move |x| (x, y)))
            .filter(|&(x, y)| pixels[y * 8 + x] == rgb(Color32::GREEN))
            .collect::<Vec<_>>();
        // 2 by 4 points at 2 pixels a point.
        assert_eq!(green.len(), 4 * 8);
        assert!(green.iter().all(|&(x, _)| x < 4));
    }

    #[test]
    fn textures_are_sampled_and_tinted() {
        let mut textures = Textures::default();
        let id = TextureId::Managed(1);
        textures.apply(
            id,
            &ImageDelta::full(
                ColorImage::new([2, 1], vec![Color32::WHITE, Color32::TRANSPARENT]),
                TextureOptions::NEAREST,
            ),
        );
        let mut mesh = Mesh::with_texture(id);
        mesh.add_rect_with_uv(
            Rect::from_min_max(Pos2::ZERO, pos2(4.0, 2.0)),
            Rect::from_min_max(Pos2::ZERO, pos2(1.0, 1.0)),
            Color32::BLUE,
        );
        let primitives = [ClippedPrimitive {
            clip_rect: Rect::EVERYTHING,
            primitive: Primitive::Mesh(mesh),
        }];
        let pixels = draw(4, 2, 1.0, &primitives, &textures);
        // The left half of the texture is white, tinted blue; the right half
        // is transparent.
        assert_eq!(
            pixels[..4],
            [
                rgb(Color32::BLUE),
                rgb(Color32::BLUE),
                rgb(BACKGROUND),
                rgb(BACKGROUND)
            ]
        );
    }

    #[test]
    fn partial_updates_change_part_of_a_texture_and_freed_ones_go() {
        let mut textures = white_texture();
        let id = TextureId::default();
        textures.apply(
            id,
            &ImageDelta::full(
                ColorImage::new([2, 2], vec![Color32::BLACK; 4]),
                TextureOptions::NEAREST,
            ),
        );
        let mut delta = TexturesDelta::default();
        delta.set.insert(
            id,
            [ImageDelta::partial(
                [1, 1],
                ColorImage::new([1, 1], vec![Color32::WHITE]),
                TextureOptions::NEAREST,
            )]
            .into_iter()
            .collect(),
        );
        textures.set(&mut delta);
        let texture = &textures.0[&id];
        assert_eq!(
            texture.pixels,
            [
                Color32::BLACK,
                Color32::BLACK,
                Color32::BLACK,
                Color32::WHITE
            ]
        );
        delta.free.insert(id);
        textures.free(&mut delta);
        assert!(textures.0.is_empty());
        assert!(delta.is_empty());
    }

    #[test]
    fn meshes_without_a_texture_or_outside_the_window_draw_nothing() {
        let mut missing = rect(Rect::from_min_max(Pos2::ZERO, pos2(4.0, 4.0)), Color32::RED);
        if let Primitive::Mesh(mesh) = &mut missing.primitive {
            mesh.texture_id = TextureId::Managed(9);
        }
        let outside = rect(
            Rect::from_min_max(pos2(-10.0, -10.0), pos2(-2.0, 20.0)),
            Color32::RED,
        );
        let pixels = draw(4, 4, 1.0, &[missing, outside], &white_texture());
        assert!(pixels.iter().all(|&pixel| pixel == rgb(BACKGROUND)));
    }
}
