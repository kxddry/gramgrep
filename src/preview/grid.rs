use super::motion::{DETAIL_EDGE, SCENE_CUT, SECOND, Samples, TILE_EDGE};
use anyhow::{Context, Result, ensure};
use image::{
    DynamicImage, ImageDecoder, Rgb, RgbImage,
    codecs::jpeg::{JpegDecoder, JpegEncoder},
    imageops,
};
use serde_json::{Value, json};
use std::io::Cursor;

const INVALID: &str = "VIDEO_DECODE_FAILED: Invalid frame image.";
const MAX_SIDE: u32 = 1664;
const GAP: u32 = 6;
const FOOTER: u32 = 30;
const PADDING: u32 = 8;
const FONT_SCALE: u32 = 2;

fn timecode(us: i64) -> String {
    let ms = (us as f64 / 1000.0).round_ties_even() as i64;
    format!("{:02}:{:02}.{:03}", ms / 60_000, ms / 1000 % 60, ms % 1000)
}

// Compare small RGB proxies. A local change such as a new control on a
// static screen can be significant even with low mean pixel difference.
fn distance(a: &RgbImage, b: &RgbImage) -> f64 {
    let mut peak = 0;
    let mut sums = [0u32; 3];
    for (a, b) in a.pixels().zip(b.pixels()) {
        for (i, total) in sums.iter_mut().enumerate() {
            let diff = a[i].abs_diff(b[i]);
            peak = peak.max(diff);
            *total += u32::from(diff);
        }
    }
    let mean = sums.into_iter().max().unwrap() as f64 / f64::from(a.width() * a.height());
    (mean / 3.0).max(f64::from(peak) / 32.0)
}

fn choose(samples: &Samples, frames: &[(i64, RgbImage)]) -> Vec<usize> {
    if samples.mode == "uniform" || frames.len() <= 2 {
        return (0..frames.len()).collect();
    }
    let proxies: Vec<_> = frames
        .iter()
        .map(|(_, im)| imageops::thumbnail(im, 48, 32))
        .collect();
    let last = frames.len() - 1;
    let step = (frames[last].0 - frames[0].0) as f64 / (samples.budget - 1) as f64;
    let mut selected = vec![0, last];
    let mut remaining = Vec::new();
    for i in 1..last {
        let strength = if samples.mode == "sparse" {
            distance(&proxies[i - 1], &proxies[i]) / SCENE_CUT
        } else {
            samples.scores.get(&frames[i].0).copied().unwrap_or(0.0) / SCENE_CUT
        };
        remaining.push((i, step * strength.min(1.0)));
    }
    let mut checked = 0;
    while selected.len() < samples.budget {
        remaining.retain(|&(i, _)| {
            selected[checked..]
                .iter()
                .all(|&s| distance(&proxies[i], &proxies[s]) >= 1.0)
        });
        checked = selected.len();
        let priority = |(i, bonus): &(usize, f64)| {
            let gap = selected
                .iter()
                .map(|&s| (frames[*i].0 - frames[s].0).abs())
                .min()
                .unwrap();
            gap as f64 + bonus
        };
        let Some(&(winner, _)) = remaining
            .iter()
            .rev()
            .max_by(|a, b| priority(a).total_cmp(&priority(b)))
        else {
            break;
        };
        selected.push(winner);
    }
    selected.sort_unstable();
    selected
}

fn layout(n: u32, width: u32, height: u32) -> (u32, u32, u32, u32) {
    let mut best = -1.0;
    let mut result = (1, 1, width, height);
    let label_width = text_width("00") + text_width("1440:00.000") + PADDING * 3;
    for cols in 1..=5.min(n) {
        let rows = n.div_ceil(cols);
        let max_w = (MAX_SIDE - GAP * (cols + 1)) / cols;
        let max_h = (MAX_SIDE - GAP * (rows + 1)) / rows - FOOTER;
        let scale = (max_w as f64 / width as f64)
            .min(max_h as f64 / height as f64)
            .min(1.0);
        let w = ((width as f64 * scale) as u32).max(label_width);
        let h = ((height as f64 * scale) as u32).max(1);
        let ratio = (cols * w) as f64 / (rows * (h + FOOTER)) as f64;
        let score =
            scale.powi(2) * n as f64 / (rows * cols) as f64 * ratio.min(1.0 / ratio).powf(0.4);
        if score > best {
            best = score;
            result = (cols, rows, w, h);
        }
    }
    result
}

// Fixed 5x7 digits avoid depending on fonts installed on the host.
fn glyph(c: u8) -> ([u8; 7], u32) {
    let rows = match c {
        b'0' => [14, 17, 19, 21, 25, 17, 14],
        b'1' => [4, 12, 4, 4, 4, 4, 14],
        b'2' => [14, 17, 1, 2, 4, 8, 31],
        b'3' => [30, 1, 1, 14, 1, 1, 30],
        b'4' => [2, 6, 10, 18, 31, 2, 2],
        b'5' => [31, 16, 16, 30, 1, 1, 30],
        b'6' => [6, 8, 16, 30, 17, 17, 14],
        b'7' => [31, 1, 2, 4, 8, 8, 8],
        b'8' => [14, 17, 17, 14, 17, 17, 14],
        b'9' => [14, 17, 17, 15, 1, 2, 12],
        b':' => return ([0, 0, 1, 0, 0, 1, 0], 1),
        _ => return ([0, 0, 0, 0, 0, 0, 1], 1),
    };
    (rows, 5)
}

fn text_width(text: &str) -> u32 {
    text.bytes().map(|c| (glyph(c).1 + 1) * FONT_SCALE).sum()
}

fn label(canvas: &mut RgbImage, mut x: u32, y: u32, text: &str, color: Rgb<u8>) {
    let top = y + (FOOTER - 7 * FONT_SCALE) / 2;
    for c in text.bytes() {
        let (rows, w) = glyph(c);
        for (j, bits) in rows.iter().enumerate() {
            for i in 0..w {
                if bits & (1 << (w - 1 - i)) != 0 {
                    for dy in 0..FONT_SCALE {
                        for dx in 0..FONT_SCALE {
                            canvas.put_pixel(
                                x + i * FONT_SCALE + dx,
                                top + j as u32 * FONT_SCALE + dy,
                                color,
                            );
                        }
                    }
                }
            }
        }
        x += (w + 1) * FONT_SCALE;
    }
}

fn item(index: u32, cols: u32, time: i64, bbox: [u32; 4]) -> Value {
    json!({"index":index+1, "row":index/cols+1,"col":index%cols+1, "time_sec":time as f64 / SECOND as f64,
        "timecode":timecode(time), "bbox":bbox})
}

pub(super) fn compose(mut samples: Samples) -> Result<(Vec<u8>, Value)> {
    if samples.mode == "frame" {
        let (time, jpeg) = samples.frames.pop_first().context(INVALID)?;
        let (w, h) = JpegDecoder::new(Cursor::new(&jpeg))
            .context(INVALID)?
            .dimensions();
        ensure!(w.max(h) <= DETAIL_EDGE && w.min(h) > 0, INVALID);
        let frame = item(0, 1, time, [0, 0, w, h]);
        return Ok((
            jpeg,
            json!({"selection":"frame","width":w,"height":h,"frames":1,
            "time_sec":frame["time_sec"],"timecode":frame["timecode"],"frame_manifest":[frame]}),
        ));
    }
    let mut frames = vec![];
    for (time, jpeg) in std::mem::take(&mut samples.frames) {
        let decoder = JpegDecoder::new(Cursor::new(jpeg)).context(INVALID)?;
        let (w, h) = decoder.dimensions();
        ensure!(w.max(h) <= TILE_EDGE && w.min(h) > 0, INVALID);
        let rgb = DynamicImage::from_decoder(decoder)
            .context(INVALID)?
            .into_rgb8();
        frames.push((time, rgb));
    }
    let first = &frames.first().context(INVALID)?.1;
    let selected = choose(&samples, &frames);
    let (cols, rows, w, h) = layout(selected.len() as u32, first.width(), first.height());
    let width = cols * (w + GAP) + GAP;
    let height = rows * (h + GAP + FOOTER) + GAP;
    ensure!(width.max(height) <= MAX_SIDE, INVALID);
    let mut canvas = RgbImage::from_pixel(width, height, Rgb([12, 15, 20]));
    let footer = RgbImage::from_pixel(w, FOOTER, Rgb([34, 40, 49]));
    let mut manifest = vec![];
    for (n, index) in selected.into_iter().enumerate() {
        let (time, src) = &frames[index];
        let n = n as u32;
        let x = GAP + (n % cols) * (w + GAP);
        let y = GAP + (n / cols) * (h + FOOTER + GAP);
        let scale = (w as f64 / src.width() as f64)
            .min(h as f64 / src.height() as f64)
            .min(1.0);
        let fw = (src.width() as f64 * scale).round().max(1.0) as u32;
        let fh = (src.height() as f64 * scale).round().max(1.0) as u32;
        let left = x + (w - fw) / 2;
        let top = y + (h - fh) / 2;
        let resized;
        let tile = if (fw, fh) == src.dimensions() {
            src
        } else {
            resized = imageops::resize(src, fw, fh, imageops::FilterType::Triangle);
            &resized
        };
        imageops::replace(&mut canvas, tile, left.into(), top.into());
        imageops::replace(&mut canvas, &footer, x.into(), (y + h).into());
        let timestamp = timecode(*time);
        label(
            &mut canvas,
            x + PADDING,
            y + h,
            &format!("{:02}", n + 1),
            Rgb([113, 215, 221]),
        );
        label(
            &mut canvas,
            x + w - PADDING - text_width(&timestamp),
            y + h,
            &timestamp,
            Rgb([242, 246, 250]),
        );
        manifest.push(item(n, cols, *time, [left, top, left + fw, top + fh]));
    }
    let mut jpeg = vec![];
    JpegEncoder::new_with_quality(&mut jpeg, 89)
        .encode_image(&canvas)
        .context(INVALID)?;
    Ok((
        jpeg,
        json!({"selection":samples.mode, "width":width,"height":height,"frames":manifest.len(),
        "frame_manifest":manifest, "grid":{"cols":cols,"rows":rows,"tile_width":w,"tile_height":h}}),
    ))
}
