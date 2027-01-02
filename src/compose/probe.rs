use super::*;
use std::{
    fs::File,
    io::{Read, Seek, SeekFrom},
    process::Stdio,
    time::Duration,
};
use tokio::io::AsyncReadExt;

const BAD: &str =
    "VIDEO_UNSUPPORTED: cannot verify video, use file_mode=document for original bytes";
const MAX_PIXELS: i64 = 4096 * 2160;
const THUMB_SIDE: f64 = 320.;
const THUMB_BYTES: usize = 20_000;

async fn run(
    file: &mut File,
    program: &str,
    format: &str,
    protocol: &str,
    args: &[&str],
) -> Result<Vec<u8>> {
    file.rewind()?;
    let mut child = crate::decoder::command(program)
        .context("VIDEO_UNAVAILABLE: decoder unavailable")?
        .args([
            "-v",
            "error",
            "-max_alloc",
            "33554432",
            "-max_streams",
            "16",
            "-threads",
            "1",
            "-max_pixels",
            &MAX_PIXELS.to_string(),
            "-protocol_whitelist",
            protocol,
            "-format_whitelist",
            format,
            "-i",
            &format!("{protocol}:"),
        ])
        .args(args)
        .stdin(Stdio::from(file.try_clone()?))
        .spawn()
        .context("VIDEO_UNAVAILABLE: decoder unavailable")?;
    let mut out = vec![];
    let mut stdout = child.stdout.take().context(BAD)?.take(256 * 1024);
    tokio::time::timeout(Duration::from_secs(20), async {
        stdout.read_to_end(&mut out).await?;
        ensure!(stdout.limit() > 0 && child.wait().await?.success(), BAD);
        Ok::<_, anyhow::Error>(())
    })
    .await
    .context(BAD)??;
    Ok(out)
}

fn fast_start<R: Read + Seek>(f: &mut R) -> std::io::Result<bool> {
    let end = f.seek(SeekFrom::End(0))?;
    f.rewind()?;
    for _ in 0..64 {
        let pos = f.stream_position()?;
        let mut header = [0u8; 8];
        f.read_exact(&mut header)?;
        let mut size = u32::from_be_bytes(header[..4].try_into().unwrap()) as u64;
        if size == 1 {
            let mut wide = [0; 8];
            f.read_exact(&mut wide)?;
            size = u64::from_be_bytes(wide);
        }
        if size < f.stream_position()? - pos || size > end.saturating_sub(pos) {
            return Ok(false);
        }
        match &header[4..] {
            b"moov" => return Ok(true),
            b"mdat" | b"moof" => return Ok(false),
            _ => f.seek(SeekFrom::Start(pos + size))?,
        };
    }
    Ok(false)
}
fn number(v: &Value) -> Option<f64> {
    v.as_f64()
        .or_else(|| v.as_str()?.parse().ok())
        .filter(|n| n.is_finite())
}
fn dimensions(v: &Value) -> Result<(i32, i32)> {
    let mut w = number(&v["width"]).context(BAD)?;
    let h = number(&v["height"]).context(BAD)?;
    ensure!(w > 1. && h > 1. && w * h <= MAX_PIXELS as f64, BAD);
    if let Some(s) = v["sample_aspect_ratio"]
        .as_str()
        .filter(|s| !matches!(*s, "N/A" | "0:1"))
    {
        let (x, y) = s.split_once(':').context(BAD)?;
        w = (w * x.parse::<f64>().context(BAD)? / y.parse::<f64>().context(BAD)?).round();
    }
    let angle = v["side_data_list"]
        .as_array()
        .into_iter()
        .flatten()
        .find_map(|s| number(&s["rotation"]))
        .or_else(|| number(&v["tags"]["rotate"]))
        .unwrap_or_default();
    ensure!(
        angle % 90. == 0. && w > 1. && w * h <= MAX_PIXELS as f64,
        BAD
    );
    Ok(if angle % 180. == 0. {
        (w as i32, h as i32)
    } else {
        (h as i32, w as i32)
    })
}
pub(super) struct Video {
    pub attr: t::DocumentAttributeVideo,
    pub mime: &'static str,
    pub thumb: Option<Vec<u8>>,
}
impl Video {
    pub fn report(&self, index: usize) -> Value {
        let a = &self.attr;
        json!({"index":index,"width":a.w,"height":a.h,"duration":a.duration,"mime":self.mime,"streaming":a.supports_streaming,"has_audio":!a.nosound,"thumbnail":self.thumb.is_some(),"verified":null})
    }
}
pub(super) async fn video(file: &mut File) -> Result<Video> {
    let args = [
        "-show_entries",
        "stream=codec_name,codec_type,width,height,duration,sample_aspect_ratio:stream_disposition=attached_pic:stream_side_data=rotation:stream_tags=rotate:format=duration:format_tags=major_brand",
        "-of",
        "json",
    ];
    let (protocol, bytes) = match run(file, "ffprobe", "mov", "fd", &args).await {
        Ok(b) => ("fd", b),
        Err(_) => ("pipe", run(file, "ffprobe", "mov", "pipe", &args).await?),
    };
    let data: Value = serde_json::from_slice(&bytes).context(BAD)?;
    let streams = data["streams"].as_array().context(BAD)?;
    let v = streams
        .iter()
        .find(|s| s["codec_type"] == "video" && s["disposition"]["attached_pic"] != 1)
        .context(BAD)?;
    let (w, h) = dimensions(v)?;
    let duration = number(&v["duration"])
        .or_else(|| number(&data["format"]["duration"]))
        .filter(|n| *n > 0.)
        .context(BAD)?;
    let video_codec = Some(
        match v["codec_name"].as_str() {
            Some("h264") => "h264",
            Some("hevc") => "h265",
            Some("av1") => "av1",
            _ => bail!(BAD),
        }
        .to_owned(),
    );
    let qt = data["format"]["tags"]["major_brand"]
        .as_str()
        .is_some_and(|s| s.trim() == "qt");
    let attr = t::DocumentAttributeVideo {
        w,
        h,
        duration,
        video_codec,
        nosound: !streams.iter().any(|s| s["codec_type"] == "audio"),
        round_message: false,
        supports_streaming: !qt && fast_start(file).unwrap_or(false),
        preload_prefix_size: None,
        video_start_ts: None,
    };
    let scale = (THUMB_SIDE / w.max(h) as f64).min(1.);
    let filter = format!(
        "scale={}:{},setsar=1",
        ((w as f64 * scale).round() as i32).max(1),
        ((h as f64 * scale).round() as i32).max(1)
    );
    let thumb = run(
        file,
        "ffmpeg",
        "mov",
        protocol,
        &[
            "-map",
            "0:V:0",
            "-frames:v",
            "1",
            "-vf",
            &filter,
            "-threads",
            "1",
            "-c:v",
            "mjpeg",
            "-q:v",
            "8",
            "-f",
            "image2pipe",
            "pipe:1",
        ],
    )
    .await
    .ok()
    .filter(|v| v.starts_with(&[255, 216]) && v.len() < THUMB_BYTES);
    Ok(Video {
        attr,
        mime: if qt { "video/quicktime" } else { "video/mp4" },
        thumb,
    })
}
pub(super) fn verify(report: &mut Value, media: &e::MessageMedia) -> bool {
    report["verified"] = json!(false);
    if let e::MessageMedia::Document(d) = media
        && let Some(e::Document::Document(doc)) = &d.document
    {
        for attr in &doc.attributes {
            if let e::DocumentAttribute::Video(v) = attr {
                let kind = if doc
                    .attributes
                    .iter()
                    .any(|a| matches!(a, e::DocumentAttribute::Animated))
                {
                    "animation"
                } else if d.round || v.round_message {
                    "video_note"
                } else {
                    "video"
                };
                report["telegram"] = json!({"width":v.w,"height":v.h,"duration":v.duration,"mime":doc.mime_type,"type":kind});
                let matches = kind == "video"
                    && v.duration > 0.
                    && report["width"] == v.w
                    && report["height"] == v.h
                    && number(&report["duration"]).is_some_and(|n| (n - v.duration).abs() < 1.);
                report["verified"] = json!(matches);
                return matches;
            }
        }
    }
    false
}
fn pack(levels: &[f64]) -> Vec<u8> {
    let peak = levels.iter().copied().fold(f64::NEG_INFINITY, f64::max);
    let mut packed = vec![0; (levels.len() * 5).div_ceil(8)];
    for (i, &db) in levels.iter().enumerate() {
        let value = (31. * 10_f64.powf((db - peak) / 20.)).round() as u16;
        let bit = i * 5;
        let bytes = (value << (bit % 8)).to_le_bytes();
        packed[bit / 8] |= bytes[0];
        if bit % 8 > 3 {
            packed[bit / 8 + 1] |= bytes[1]
        }
    }
    packed
}
pub(super) async fn voice(
    file: &mut File,
    require_opus: bool,
) -> Result<t::DocumentAttributeAudio> {
    let mut attr = t::DocumentAttributeAudio {
        voice: true,
        duration: 0,
        title: None,
        performer: None,
        waveform: None,
    };
    let args = [
        "-select_streams",
        "a:0",
        "-show_entries",
        "stream=codec_name,duration",
        "-of",
        "json",
    ];
    let response = run(file, "ffprobe", "ogg", "fd", &args).await;
    let bytes = match response {
        Ok(bytes) => bytes,
        Err(_) if !require_opus => return Ok(attr),
        Err(_) => run(file, "ffprobe", "ogg", "pipe", &args)
            .await
            .context("VOICE_UNAVAILABLE: use an Ogg/Opus recording and check ffprobe")?,
    };
    let metadata: Value = serde_json::from_slice(&bytes).unwrap_or_default();
    let stream = &metadata["streams"][0];
    ensure!(
        !require_opus || stream["codec_name"] == "opus",
        "INVALID_ARGUMENT: a voice reply requires an Ogg/Opus recording"
    );
    let Some(sec) = number(&stream["duration"]).filter(|s| *s > 0. && *s <= 3600.) else {
        return Ok(attr);
    };
    attr.duration = (sec.round() as i32).max(1);
    let samples = (sec * 8000. / 100.).ceil();
    let filter = format!(
        "aformat=channel_layouts=mono:sample_rates=8000,asetnsamples=n={samples}:p=0,astats=metadata=1:reset=1:measure_perchannel=none:measure_overall=RMS_level,ametadata=mode=print:key=lavfi.astats.Overall.RMS_level:file=-"
    );
    if let Ok(data) = run(
        file,
        "ffmpeg",
        "ogg",
        "fd",
        &[
            "-map",
            "0:a:0",
            "-af",
            &filter,
            "-frames:a",
            "100",
            "-f",
            "null",
            "-",
        ],
    )
    .await
    {
        let levels: Vec<f64> = String::from_utf8_lossy(&data)
            .lines()
            .filter_map(|line| {
                line.strip_prefix("lavfi.astats.Overall.RMS_level=")?
                    .parse()
                    .ok()
            })
            .take(100)
            .collect();
        if !levels.is_empty() {
            attr.waveform = Some(pack(&levels))
        }
    }
    Ok(attr)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Cursor;
    #[tokio::test]
    async fn story_voice_replies_require_opus_but_regular_notes_keep_their_fallback() -> Result<()>
    {
        use crate::preview::tests::{generate, installed};
        if !installed() {
            return Ok(());
        }
        let bytes = generate(
            "note.ogg",
            &[
                "-f",
                "lavfi",
                "-i",
                "sine=frequency=440:duration=1",
                "-c:a",
                "libopus",
            ],
        )
        .await?;
        let mut file = tempfile::tempfile()?;
        std::io::Write::write_all(&mut file, &bytes)?;
        assert!(voice(&mut file, true).await?.voice);
        file.set_len(0)?;
        assert!(voice(&mut file, true).await.is_err());
        assert_eq!(voice(&mut file, false).await?.duration, 0);
        Ok(())
    }

    #[test]
    fn validate_boxes_before_advertising_streaming() {
        assert!(fast_start(&mut Cursor::new(b"\0\0\0\x08ftyp\0\0\0\x08moov")).unwrap());
        assert!(!fast_start(&mut Cursor::new(b"\0\0\0\x08mdat\0\0\0\x08moov")).unwrap());
        assert!(!fast_start(&mut Cursor::new(b"\0\0\0\x20moov")).unwrap());
    }
    #[test]
    fn anamorphic_and_rotated() {
        assert_eq!(dimensions(&json!({"width":720,"height":480,"sample_aspect_ratio":"4:3","side_data_list":[{"rotation":-90}]})).unwrap(),(480,960));
        assert!(
            dimensions(&json!({"width":720,"height":480,"sample_aspect_ratio":"1:0"})).is_err()
        );
    }
    #[test]
    fn waveform_is_little_endian_five_bit() {
        assert_eq!(pack(&[0., 0., 0.]), [255, 127]);
        assert_eq!(pack(&[f64::NEG_INFINITY; 100]), vec![0; 63]);
    }

    #[test]
    fn animation_is_not_a_verified_video_even_with_matching_dimensions() {
        let attr = t::DocumentAttributeVideo {
            round_message: false,
            nosound: true,
            supports_streaming: true,
            duration: 3.,
            w: 720,
            h: 1280,
            preload_prefix_size: None,
            video_start_ts: None,
            video_codec: None,
        };
        let mut report = json!({"width":720,"height":1280,"duration":3.});
        let doc = t::Document {
            id: 10,
            access_hash: 3,
            file_reference: vec![],
            date: 1,
            mime_type: "video/mp4".into(),
            size: 512,
            thumbs: None,
            video_thumbs: None,
            dc_id: 2,
            attributes: vec![attr.into(), e::DocumentAttribute::Animated],
        };
        let media = t::MessageMediaDocument {
            nopremium: false,
            spoiler: false,
            video: true,
            round: false,
            voice: false,
            document: Some(doc.into()),
            alt_documents: None,
            video_cover: None,
            video_timestamp: None,
            ttl_seconds: None,
        }
        .into();
        assert!(!verify(&mut report, &media));
        assert_eq!(report["telegram"]["type"], "animation");
        assert_eq!(report["verified"], false);
    }
}
