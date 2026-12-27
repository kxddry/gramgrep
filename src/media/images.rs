use super::*;
use image::{DynamicImage, ImageDecoder, ImageReader, RgbImage, codecs::jpeg::JpegEncoder};
use std::io::Cursor;
pub(super) const TILE: u32 = 320;
const PIXELS: u64 = 25_000_000;
fn encode(img: &RgbImage) -> Result<Vec<u8>> {
    let mut output = Vec::new();
    JpegEncoder::new_with_quality(&mut output, 85).encode_image(img)?;
    Ok(output)
}
fn decode(buf: &[u8], edge: u32) -> Result<RgbImage> {
    let mut decoder = ImageReader::new(Cursor::new(buf))
        .with_guessed_format()?
        .into_decoder()?;
    let (w, h) = decoder.dimensions();
    ensure!(
        w > 0
            && h > 0
            && u64::from(w) * u64::from(h) <= PIXELS
            && decoder.total_bytes() <= PIXELS * 4,
        "IMAGE_TOO_LARGE: unsafe image dimensions"
    );
    let orientation = decoder.orientation()?;
    let mut img = DynamicImage::from_decoder(decoder)?;
    if w.max(h) > edge {
        img = img.thumbnail(edge, edge);
    }
    img.apply_orientation(orientation);
    if img.color().has_alpha() {
        let mut white = RgbImage::from_pixel(img.width(), img.height(), image::Rgb([255; 3]));
        for (dst, src) in white.pixels_mut().zip(img.into_rgba8().pixels()) {
            let alpha = u16::from(src[3]);
            for i in 0..3 {
                dst[i] = ((u16::from(src[i]) * alpha + 255 * (255 - alpha) + 127) / 255) as u8;
            }
        }
        Ok(white)
    } else {
        Ok(img.into_rgb8())
    }
}
pub(super) async fn preview(app: &App, buf: Vec<u8>, edge: u32) -> Result<(Vec<u8>, u32, u32)> {
    let permit = app.decoder.clone().acquire_owned().await?;
    tokio::task::spawn_blocking(move || {
        let _permit = permit;
        let img = decode(&buf, edge)?;
        Ok((encode(&img)?, img.width(), img.height()))
    })
    .await?
}
fn grid(tiles: Vec<Vec<u8>>) -> Result<(Vec<u8>, u32, u32)> {
    ensure!((1..=16).contains(&tiles.len()), "{NO_MEDIA}");
    let count = tiles.len() as u32;
    let cols = (count as f64).sqrt().ceil() as u32;
    let rows = count.div_ceil(cols);
    let mut sheet = RgbImage::from_pixel(cols * TILE, rows * TILE, image::Rgb([24, 24, 28]));
    for (n, buf) in tiles.into_iter().enumerate() {
        let im = decode(&buf, TILE)?;
        let x = n as u32 % cols * TILE + (TILE - im.width()) / 2;
        let y = n as u32 / cols * TILE + (TILE - im.height()) / 2;
        image::imageops::replace(&mut sheet, &im, x.into(), y.into());
    }
    Ok((encode(&sheet)?, cols, rows))
}
pub(super) async fn sheet(app: &App, out: &mut Output, tiles: Vec<Vec<u8>>) -> Result<()> {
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
    fn bounded_grid() -> Result<()> {
        let small = encode(&RgbImage::new(500, 250))?;
        assert_eq!(decode(&small, 100)?.dimensions(), (100, 50));
        assert!(decode(b"not an image", 100).is_err());
        assert!(grid(vec![small.clone(); 17]).is_err());
        let (sheet, w, h) = grid(vec![small; 3])?;
        assert_eq!((w, h), (2, 2));
        assert_eq!(decode(&sheet, 1280)?.dimensions(), (640, 640));
        Ok(())
    }
}
