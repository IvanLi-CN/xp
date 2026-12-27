//! Simple programmatic tray icon image (calm mist-teal badge).

/// Generates a 32x32 RGBA Slint image for desktop menu bar / system tray icons.
#[cfg(not(target_os = "android"))]
pub fn tray_icon_image(connected: bool) -> slint::Image {
    let size = 32usize;
    let mut buf = slint::SharedPixelBuffer::<slint::Rgba8Pixel>::new(size as u32, size as u32);
    let pixels = buf.make_mut_slice();
    let (r, g, b) = if connected {
        (0x17u8, 0x6bu8, 0x75u8)
    } else {
        (0x59u8, 0x6du8, 0x76u8)
    };
    for y in 0..size {
        for x in 0..size {
            let dx = x as f32 - 15.5;
            let dy = y as f32 - 15.5;
            let dist = (dx * dx + dy * dy).sqrt();
            let idx = y * size + x;
            if dist <= 13.0 {
                // Draw subtle diagonal route nodes inside the rounded badge.
                let n1 = ((x as f32 - 10.5).powi(2) + (y as f32 - 20.5).powi(2)).sqrt() <= 3.0;
                let n2 = ((x as f32 - 20.5).powi(2) + (y as f32 - 10.5).powi(2)).sqrt() <= 3.0;
                let line = ((x as f32 - 10.5) + (y as f32 - 20.5)).abs() <= 1.35
                    && x >= 10
                    && x <= 21
                    && y >= 10
                    && y <= 21;
                if n1 || n2 || line {
                    pixels[idx] = slint::Rgba8Pixel::new(0xf5, 0xfb, 0xfb, 0xff);
                } else {
                    pixels[idx] = slint::Rgba8Pixel::new(r, g, b, 0xff);
                }
            } else {
                pixels[idx] = slint::Rgba8Pixel::new(0, 0, 0, 0);
            }
        }
    }
    slint::Image::from_rgba8(buf)
}
