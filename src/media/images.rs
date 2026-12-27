use super::*;
use image::{DynamicImage, ImageDecoder, ImageReader, RgbImage, codecs::jpeg::JpegEncoder};
use std::io::Cursor;
const TILE: u32 = 320;
const PIXELS: u64 = 25_000_000;
const MAX_BYTES: u64 = PIXELS * 4;
fn encode(img: &RgbImage) -> Result<Vec<u8>> {
    let mut output = Vec::new();
    JpegEncoder::new_with_quality(&mut output, 85).encode_image(img)?;
    Ok(output)
}
fn decode(buf: &[u8], edge: u32) -> Result<RgbImage> {
    let mut reader = ImageReader::new(Cursor::new(buf)).with_guessed_format()?;
    let mut limits = image::Limits::default();
    limits.max_alloc = Some(MAX_BYTES);
    reader.limits(limits);
    let mut decoder = reader.into_decoder()?;
    let (w, h) = decoder.dimensions();
    ensure!(
        w > 0
            && h > 0
            && u64::from(w) * u64::from(h) <= PIXELS
            && decoder.total_bytes() <= MAX_BYTES,
        "IMAGE_TOO_LARGE: unsafe image dimensions"
    );
    let orientation = decoder.orientation()?;
    let mut img = DynamicImage::from_decoder(decoder)?;
    // Composite before averaging pixels. Invisible RGB must not bleed into edges.
    if img.color().has_alpha() {
        let mut rgba = img.into_rgba8();
        for pixel in rgba.pixels_mut() {
            let alpha = u16::from(pixel[3]);
            if alpha < 255 {
                for channel in &mut pixel.0[..3] {
                    *channel =
                        ((u16::from(*channel) * alpha + 255 * (255 - alpha) + 127) / 255) as u8;
                }
                pixel[3] = 255;
            }
        }
        img = DynamicImage::ImageRgba8(rgba);
    }
    if w.max(h) > edge {
        img = img.thumbnail(edge, edge);
    }
    img.apply_orientation(orientation);
    Ok(img.into_rgb8())
}
pub(super) async fn preview(app: &App, buf: Vec<u8>) -> Result<(Vec<u8>, u32, u32)> {
    let permit = app.decoder.clone().acquire_owned().await?;
    tokio::task::spawn_blocking(move || {
        let _permit = permit;
        let img = decode(&buf, 1280)?;
        Ok((encode(&img)?, img.width(), img.height()))
    })
    .await?
}
pub(super) async fn tile(app: &App, account: &Account, s: &Source) -> Result<RgbImage> {
    let buf = if s.info["mime_type"]
        .as_str()
        .is_some_and(|m| m.starts_with("image/"))
    {
        bytes(account, &s.media, 15 * MIB).await?
    } else {
        let thumb = document(&s.media)
            .context(NO_MEDIA)?
            .thumbs()
            .into_iter()
            .max_by_key(|t| t.size())
            .context(NO_MEDIA)?;
        bytes(account, &thumb, 15 * MIB).await?
    };
    let permit = app.decoder.clone().acquire_owned().await?;
    tokio::task::spawn_blocking(move || {
        let _permit = permit;
        decode(&buf, TILE)
    })
    .await?
}
fn grid(tiles: Vec<RgbImage>) -> Result<(Vec<u8>, u32, u32)> {
    ensure!((1..=SHEET_LIMIT).contains(&tiles.len()), "{NO_MEDIA}");
    let count = tiles.len() as u32;
    let cols = (count as f64).sqrt().ceil() as u32;
    let rows = count.div_ceil(cols);
    let mut sheet = RgbImage::from_pixel(cols * TILE, rows * TILE, image::Rgb([24, 24, 28]));
    for (n, im) in tiles.into_iter().enumerate() {
        ensure!(im.width().max(im.height()) <= TILE, "{INVALID}");
        let x = n as u32 % cols * TILE + (TILE - im.width()) / 2;
        let y = n as u32 / cols * TILE + (TILE - im.height()) / 2;
        image::imageops::replace(&mut sheet, &im, x.into(), y.into());
    }
    Ok((encode(&sheet)?, cols, rows))
}
pub(super) async fn sheet(app: &App, out: &mut Output, tiles: Vec<RgbImage>) -> Result<()> {
    let permit = app.decoder.clone().acquire_owned().await?;
    let (jpeg, cols, rows) = tokio::task::spawn_blocking(move || {
        let _permit = permit;
        grid(tiles)
    })
    .await??;
    out.data["bytes"] = json!(jpeg.len());
    out.data["width"] = json!(cols * TILE);
    out.data["height"] = json!(rows * TILE);
    out.data["labels"] = json!(
        out.data["items"]
            .as_array()
            .context(NO_MEDIA)?
            .iter()
            .map(|t| &t["target"])
            .collect::<Vec<_>>()
    );
    out.images.push(jpeg);
    out.data["grid"] = json!({"cols":cols,"rows":rows,"width":cols*TILE,"height":rows*TILE});
    Ok(())
}
#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn transparent_pixels_cannot_tint_thumbnails() -> Result<()> {
        let thumbnail = |hidden: u8| -> Result<_> {
            let mut src = image::RgbaImage::new(2, 1);
            src.put_pixel(0, 0, image::Rgba([hidden, 0, 0, 0]));
            src.put_pixel(1, 0, image::Rgba([0, 0, 255, 255]));
            let mut buf = Cursor::new(Vec::new());
            src.write_to(&mut buf, image::ImageFormat::Png)?;
            decode(buf.get_ref(), 1)
        };
        assert_eq!(thumbnail(0)?, thumbnail(255)?);
        Ok(())
    }
    #[test]
    fn bounded_grid() -> Result<()> {
        let small = encode(&RgbImage::new(500, 250))?;
        assert_eq!(decode(&small, 100)?.dimensions(), (100, 50));
        assert!(decode(b"not an image", 100).is_err());
        let tile = decode(&small, TILE)?;
        assert!(grid(vec![tile.clone(); 17]).is_err());
        let (sheet, w, h) = grid(vec![tile; 3])?;
        assert_eq!((w, h), (2, 2));
        assert_eq!(decode(&sheet, 1280)?.dimensions(), (640, 640));
        Ok(())
    }
}
