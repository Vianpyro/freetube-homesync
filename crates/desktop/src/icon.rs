//! The tray icon pixels: FreeTube's red play triangle plus a status dot.

use crate::view::IconKind;

const SIZE: u32 = 32;
const RED: [u8; 4] = [0xE0, 0x30, 0x30, 0xFF];
const GREEN: [u8; 4] = [0x2E, 0xB8, 0x4B, 0xFF];
const ORANGE: [u8; 4] = [0xF0, 0x90, 0x20, 0xFF];

/// RGBA pixels, width and height of the icon for `kind`.
pub fn rgba(kind: IconKind) -> (Vec<u8>, u32, u32) {
    let dot = match kind {
        IconKind::Ok => GREEN,
        IconKind::Warning => ORANGE,
        IconKind::Error => RED,
    };
    let mut px = Vec::with_capacity((SIZE * SIZE * 4) as usize);
    for y in 0..SIZE as i32 {
        for x in 0..SIZE as i32 {
            let in_dot = (x - 26).pow(2) + (y - 26).pow(2) <= 25;
            // Triangle: base on x = 6, apex at (26, 16).
            let in_triangle = (6..=26).contains(&x) && (y - 16).abs() * 20 <= 12 * (26 - x);
            px.extend(if in_dot {
                dot
            } else if in_triangle {
                RED
            } else {
                [0; 4]
            });
        }
    }
    (px, SIZE, SIZE)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn at(px: &[u8], x: usize, y: usize) -> [u8; 4] {
        let i = (y * 32 + x) * 4;
        px[i..i + 4].try_into().unwrap()
    }

    #[test]
    fn rgba_is_32_square_and_dot_colour_differs_by_kind() {
        let dots: Vec<_> = [IconKind::Ok, IconKind::Warning, IconKind::Error]
            .map(|k| {
                let (px, w, h) = rgba(k);
                assert_eq!((px.len(), w, h), (32 * 32 * 4, 32, 32));
                // Outside the dot and the triangle: transparent. Inside the triangle: red.
                assert_eq!(at(&px, 0, 0), [0; 4]);
                assert_eq!(at(&px, 10, 16), RED);
                assert_eq!(at(&px, 26, 4), [0; 4]);
                assert_eq!(at(&px, 6, 3), [0; 4]);
                assert_eq!(at(&px, 31, 31), [0; 4]);
                at(&px, 26, 26)
            })
            .to_vec();
        assert_eq!(dots, [GREEN, ORANGE, RED]);
    }
}
