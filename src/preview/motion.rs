use super::{check_size, grid};
use crate::Output;
use anyhow::{Context, Result, ensure};
use serde_json::{Value, json};
use std::{
    collections::{BTreeMap, BTreeSet},
    path::Path,
    time::Duration,
};
use tokio::{fs, io::AsyncReadExt, process::Command, time::timeout};

pub(super) const SECOND: i64 = 1_000_000;
pub(super) const SCENE_CUT: f64 = 8.0;
pub(super) const TILE_EDGE: u32 = 512;
pub(super) const DETAIL_EDGE: u32 = 2560;
const DAY: f64 = 86_400.0;
const MAX_TILES: usize = 16;
const MAX_PIXELS: u64 = 4096 * 2160;
const MAX_STREAMS: usize = 16;
const MAX_SCAN: usize = 4096;
const MAX_SCAN_SECONDS: i64 = 60;
const MAX_METADATA: u64 = 512 * 1024;
const MAX_JPEG: u64 = 8 * 1024 * 1024;
const MAX_TILE_JPEG: u64 = 1024 * 1024;
const PROCESS_TIMEOUT: Duration = Duration::from_secs(15);
const SCAN_TIMEOUT: Duration = Duration::from_secs(8);
const SAMPLE_TIMEOUT: Duration = Duration::from_secs(23);
const FAILED: &str = "VIDEO_DECODE_FAILED: Unsupported or corrupt video stream.";
const UNAVAILABLE: &str = "FFMPEG_UNAVAILABLE: Video inspection requires ffmpeg and ffprobe.";
const UNSUPPORTED: &str = "VIDEO_UNSUPPORTED: Missing duration or unsupported video dimensions.";
const NO_FRAME: &str = "VIDEO_FRAME_UNAVAILABLE: No frame at the requested position.";
const TIMED_OUT: &str = "VIDEO_DECODE_FAILED: Video decoder timed out.";
const INVALID: &str = "INVALID_ARGUMENT: Invalid video inspection controls.";
const SOURCE: &str = "video.bin";

struct Selection {
    start: Option<f64>,
    end: Option<f64>,
    at: Option<f64>,
    frames: Option<usize>,
}

impl Selection {
    fn parse(args: &Value) -> Result<Self> {
        let seconds = |key: &str| -> Result<_> {
            if args[key].is_null() {
                return Ok(None);
            }
            let t = args[key].as_f64().context(INVALID)?;
            ensure!((0.0..=DAY).contains(&t), INVALID);
            Ok(Some(t))
        };
        let start = seconds("start_sec")?;
        let end = seconds("end_sec")?;
        let at = seconds("at_sec")?;
        let frames = if args["frames"].is_null() {
            None
        } else {
            let count = args["frames"].as_u64().context(INVALID)?;
            ensure!((2..=MAX_TILES as u64).contains(&count), INVALID);
            Some(count as usize)
        };
        ensure!(
            at.is_none() || (start.is_none() && end.is_none() && frames.is_none()),
            INVALID
        );
        ensure!(end.is_none_or(|e| e > start.unwrap_or(0.0)), INVALID);
        Ok(Self {
            start,
            end,
            at,
            frames,
        })
    }

    fn bounds(&self, duration: f64) -> Result<(i64, i64)> {
        let us = |s: f64| (s * SECOND as f64).round_ties_even() as i64;
        if let Some(at) = self.at {
            ensure!(
                at < duration,
                "INVALID_ARGUMENT: at_sec must be before the video ends."
            );
            return Ok((0, us(at) + 1));
        }
        let start = us(self.start.unwrap_or(0.0));
        let end = us(self.end.unwrap_or(duration));
        ensure!(
            start < end && end <= us(duration),
            "INVALID_ARGUMENT: Window must lie inside the video."
        );
        Ok((start, end))
    }
}

pub(crate) fn validate_video(args: &Value) -> Result<()> {
    Selection::parse(args).map(|_| ())
}

pub(super) struct Samples {
    pub frames: BTreeMap<i64, Vec<u8>>,
    pub scores: BTreeMap<i64, f64>,
    pub mode: &'static str,
    pub budget: usize,
}

fn decoder(dir: &Path, binary: &str) -> Result<Command> {
    let mut cmd = crate::decoder::command(binary)?;
    cmd.current_dir(dir);
    cmd.args([
        "-v",
        "error",
        "-max_alloc",
        "33554432",
        "-max_pixels",
        &MAX_PIXELS.to_string(),
        "-max_streams",
        &MAX_STREAMS.to_string(),
        "-protocol_whitelist",
        "file",
        "-format_whitelist",
        "mov,matroska,webm,gif,avi,mpeg,mpegts,flv",
        "-threads",
        "1",
    ]);
    Ok(cmd)
}

async fn run(cmd: &mut Command) -> Result<String> {
    let mut child = cmd.spawn().context(UNAVAILABLE)?;
    let mut output = child.stdout.take().context(FAILED)?.take(MAX_METADATA + 1);
    let result = timeout(PROCESS_TIMEOUT, async {
        let mut data = String::new();
        output.read_to_string(&mut data).await.context(FAILED)?;
        ensure!(data.len() as u64 <= MAX_METADATA, FAILED);
        ensure!(child.wait().await.context(FAILED)?.success(), FAILED);
        Ok(data)
    })
    .await;
    if !matches!(result, Ok(Ok(_))) {
        let _ = child.kill().await;
    }
    result.context(TIMED_OUT)?
}

fn number(value: &Value) -> f64 {
    value
        .as_f64()
        .or_else(|| value.as_str()?.parse().ok())
        .filter(|n| n.is_finite())
        .unwrap_or_default()
}

struct Input<'a> {
    dir: &'a Path,
    stream: u64,
    indexed: bool,
    duration: f64,
    has_audio: bool,
}

async fn probe(dir: &Path) -> Result<Input<'_>> {
    let raw = run(decoder(dir, "ffprobe")?.args(["-show_entries",
        "stream=index,codec_type,width,height,start_time,duration,avg_frame_rate,nb_frames:stream_disposition=attached_pic:format=format_name,start_time,duration",
        "-of","json","-i",SOURCE])).await?;
    let data: Value = serde_json::from_str(&raw).context(FAILED)?;
    let streams = data["streams"].as_array().context(UNSUPPORTED)?;
    ensure!(streams.len() <= MAX_STREAMS, UNSUPPORTED);
    let v = streams
        .iter()
        .find(|s| s["codec_type"] == "video" && s["disposition"]["attached_pic"] != 1)
        .context(UNSUPPORTED)?;
    let pixels = v["width"]
        .as_u64()
        .unwrap_or_default()
        .saturating_mul(v["height"].as_u64().unwrap_or_default());
    ensure!((1..=MAX_PIXELS).contains(&pixels), UNSUPPORTED);
    let container = &data["format"];
    let stream_duration = number(&v["duration"]);
    let mut duration = number(&container["duration"]);
    if stream_duration > 0.0 {
        let offset = if v["start_time"].is_null() {
            0.0
        } else {
            number(&v["start_time"]) - number(&container["start_time"])
        };
        duration = stream_duration + offset.max(0.0);
    } else if duration <= 0.0
        && let Some((num, den)) = v["avg_frame_rate"].as_str().and_then(|r| r.split_once('/'))
    {
        let fps =
            num.parse::<f64>().context(UNSUPPORTED)? / den.parse::<f64>().context(UNSUPPORTED)?;
        duration = number(&v["nb_frames"]) / fps;
    }
    ensure!(duration > 0.0 && duration <= DAY, UNSUPPORTED);
    Ok(Input {
        dir,
        stream: v["index"].as_u64().context(UNSUPPORTED)?,
        indexed: !matches!(container["format_name"].as_str(), Some("mpeg" | "mpegts")),
        duration,
        has_audio: streams.iter().any(|s| s["codec_type"] == "audio"),
    })
}

// Seek to a preceding keyframe, leaving the half-open interval check to trim.
// Both passes use the same presentation clock in integer microseconds.
fn ffmpeg(input: &Input<'_>, seek: i64) -> Result<Command> {
    let mut cmd = decoder(input.dir, "ffmpeg")?;
    cmd.args([
        "-nostdin",
        "-filter_threads",
        "1",
        "-copyts",
        "-start_at_zero",
    ]);
    // On unindexed MPEG streams -ss can skip to the *next* keyframe,
    // dropping the beginning of a window or the entire requested frame.
    if seek > 0 && input.indexed {
        cmd.args([
            "-noaccurate_seek",
            "-ss",
            &format!("{:.6}", seek as f64 / SECOND as f64),
        ]);
    }
    cmd.args([
        "-i",
        SOURCE,
        "-map",
        &format!("0:{}", input.stream),
        "-an",
        "-sn",
        "-dn",
        "-map_metadata",
        "-1",
    ]);
    Ok(cmd)
}

fn timestamps(raw: &str, key: &str, start: i64, end: i64) -> Result<Vec<(i64, f64)>> {
    let mut lines = raw.lines();
    let mut result = vec![];
    while let Some(header) = lines.next() {
        let pts = header
            .split_once("pts:")
            .and_then(|(_, s)| s.split_whitespace().next())
            .context(FAILED)?
            .parse::<i64>()
            .context(FAILED)?;
        let value = lines
            .next()
            .and_then(|s| s.strip_prefix(key))
            .context(FAILED)?
            .parse::<f64>()
            .context(FAILED)?;
        ensure!((start..end).contains(&pts) && value.is_finite(), FAILED);
        result.push((pts, value));
    }
    Ok(result)
}

async fn scan(
    input: &Input<'_>,
    start: i64,
    end: i64,
    tail: bool,
) -> Result<Option<BTreeMap<i64, f64>>> {
    let seek = if tail { start.max(end - SECOND) } else { start };
    // Without an input seek, discard the prefix before collecting metadata.
    let start = if input.indexed { start } else { seek };
    let filter = format!(
        "settb=AVTB,trim=start_pts={start}:end_pts={end},scale=96:54:flags=area,format=yuv420p,scdet,metadata=mode=print:key=lavfi.scd.score:file=-"
    );
    let raw = run(ffmpeg(input, seek)?.args([
        "-vf",
        &filter,
        "-frames:v",
        &(MAX_SCAN + 1).to_string(),
        "-fps_mode",
        "passthrough",
        "-f",
        "null",
        "-",
    ]))
    .await?;
    let scores = timestamps(&raw, "lavfi.scd.score=", start, end)?;
    Ok((scores.len() <= MAX_SCAN).then(|| scores.into_iter().collect()))
}

async fn last_pts(input: &Input<'_>, start: i64, end: i64) -> Result<i64> {
    let scores = scan(input, start, end, true)
        .await?
        .context("VIDEO_SCAN_LIMIT: Too many frames in tail lookup.")?;
    scores.keys().next_back().copied().context(NO_FRAME)
}

// Scale in display coordinates, after FFmpeg's autorotation. The detail filter
// never enlarges a source with square pixels.
fn scale(detail: bool) -> String {
    if detail {
        format!(
            "scale=w='max(2,trunc(min(min(iw*sar,{DETAIL_EDGE}),{DETAIL_EDGE}*dar)/2)*2)':h='max(2,trunc(min(min(ih,{DETAIL_EDGE}),{DETAIL_EDGE}/dar)/2)*2)',setsar=1"
        )
    } else {
        let half = TILE_EDGE / 2;
        format!(
            "scale=w='if(gte(dar,1),{TILE_EDGE},max(2,trunc({half}*dar)*2))':h='if(gte(dar,1),max(2,trunc({half}/dar)*2),{TILE_EDGE})',setsar=1"
        )
    }
}

async fn render(
    input: &Input<'_>,
    start: i64,
    end: i64,
    wanted: &[i64],
    detail: bool,
) -> Result<BTreeMap<i64, Vec<u8>>> {
    let count = wanted.len().max(1);
    let mut filter = format!("settb=AVTB,trim=start_pts={start}:end_pts={end},");
    if !wanted.is_empty() {
        let select = wanted
            .iter()
            .map(|t| format!("eq(pts,{t})"))
            .collect::<Vec<_>>()
            .join("+");
        filter.push_str(&format!("select='{select}',"));
    }
    let scale = scale(detail);
    filter.push_str(&format!("trim=end_frame={count},{scale},metadata=mode=add:key=gf.pts:value=1,metadata=mode=print:key=gf.pts:file=-"));
    let raw = run(ffmpeg(input, start)?.args([
        "-vf",
        &filter,
        "-frames:v",
        &count.to_string(),
        "-q:v",
        if detail { "2" } else { "3" },
        "-threads",
        "1",
        "-fps_mode",
        "passthrough",
        "-fs",
        &MAX_JPEG.to_string(),
        "-f",
        "image2",
        "%d.jpg",
    ]))
    .await?;
    let times = timestamps(&raw, "gf.pts=", start, end)?;
    ensure!(
        times.len() <= count
            && (wanted.is_empty() || times.iter().map(|p| p.0).eq(wanted.iter().copied())),
        NO_FRAME
    );
    let mut frames = BTreeMap::new();
    let limit = if detail { MAX_JPEG } else { MAX_TILE_JPEG };
    for (i, (time, _)) in times.into_iter().enumerate() {
        let file = input.dir.join(format!("{}.jpg", i + 1));
        let mut jpeg = vec![];
        fs::File::open(&file)
            .await
            .context(NO_FRAME)?
            .take(limit + 1)
            .read_to_end(&mut jpeg)
            .await
            .context(FAILED)?;
        fs::remove_file(file).await.context(FAILED)?;
        ensure!(
            jpeg.len() as u64 <= limit && jpeg.starts_with(&[0xff, 0xd8]),
            FAILED
        );
        frames.insert(time, jpeg);
    }
    Ok(frames)
}

fn uniform(times: &[i64], count: usize) -> Vec<i64> {
    if times.len() <= count {
        return times.to_vec();
    }
    let mut selected = vec![times[0]];
    let last = times[times.len() - 1];
    let mut left = 1;
    let steps = (count - 1) as i64;
    for i in 1..count - 1 {
        let target = times[0] * steps + (last - times[0]) * i as i64;
        // Reserve a distinct presentation for each remaining tile.
        let right = times.len() - count + i;
        let mut j = left + times[left..right].partition_point(|t| t * steps < target);
        if j > left && target - times[j - 1] * steps <= times[j] * steps - target {
            j -= 1;
        }
        selected.push(times[j]);
        left = j + 1;
    }
    selected.push(last);
    selected
}

fn candidates(scores: &BTreeMap<i64, f64>, budget: usize, explicit: bool) -> Vec<i64> {
    let times: Vec<_> = scores.keys().copied().collect();
    if explicit {
        return uniform(&times, budget);
    }
    let mut selected = BTreeSet::from_iter(uniform(&times, 2 * budget));
    let mut changes: Vec<_> = scores.iter().filter(|(_, s)| **s > 0.0).collect();
    changes.sort_by(|a, b| b.1.total_cmp(a.1));
    selected.extend(changes.into_iter().take(budget).map(|(&t, _)| t));
    selected.into_iter().collect()
}

async fn sample(input: &Input<'_>, request: &Selection, start: i64, end: i64) -> Result<Samples> {
    if request.at.is_some() {
        let pts = last_pts(input, start, end).await?;
        return Ok(Samples {
            frames: render(input, (pts - SECOND).max(0), end, &[pts], true).await?,
            scores: BTreeMap::new(),
            mode: "frame",
            budget: 1,
        });
    }
    let span = end - start;
    let scores = if span <= MAX_SCAN_SECONDS * SECOND {
        match timeout(SCAN_TIMEOUT, scan(input, start, end, false)).await {
            Ok(result) => result?,
            Err(_) => None,
        }
    } else {
        None
    };
    let cuts = scores
        .iter()
        .flat_map(|s| s.values())
        .filter(|&&s| s >= SCENE_CUT)
        .count();
    let coverage = 1 + (2.0 * (span as f64 / SECOND as f64).sqrt()).ceil() as usize;
    let budget = request
        .frames
        .unwrap_or(coverage.max(cuts + 2).clamp(4, MAX_TILES));
    let explicit = request.frames.is_some();
    let (frames, mode) = if let Some(map) = &scores {
        ensure!(!map.is_empty(), NO_FRAME);
        let wanted = candidates(map, budget, explicit);
        (render(input, start, end, &wanted, false).await?, "adaptive")
    } else {
        let last = last_pts(input, start, end).await?;
        let count = if explicit { budget } else { 2 * budget };
        let mut frames = BTreeMap::new();
        if last > start {
            for i in 0..count - 1 {
                let t = start + (last - start) * i as i64 / (count - 1) as i64;
                frames.extend(render(input, t, end, &[], false).await?);
            }
        }
        frames.extend(render(input, start.max(last - SECOND), end, &[last], false).await?);
        (frames, "sparse")
    };
    ensure!(!frames.is_empty(), NO_FRAME);
    Ok(Samples {
        frames,
        scores: scores.unwrap_or_default(),
        mode: if explicit { "uniform" } else { mode },
        budget,
    })
}

pub async fn video(bytes: &[u8], args: &Value) -> Result<Output> {
    let request = Selection::parse(args)?;
    check_size(bytes)?;
    let mut builder = tempfile::Builder::new();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        builder.permissions(std::fs::Permissions::from_mode(0o700));
    }
    let tmp = builder.prefix("tdotme-").tempdir().context(FAILED)?;
    let dir = tmp.path();
    fs::write(dir.join(SOURCE), bytes).await.context(FAILED)?;
    let input = probe(dir).await?;
    let (duration, has_audio) = (input.duration, input.has_audio);
    let (start, end) = request.bounds(duration)?;
    let samples = timeout(SAMPLE_TIMEOUT, sample(&input, &request, start, end))
        .await
        .context(TIMED_OUT)??;
    drop(tmp);
    let (jpeg, mut data) = tokio::task::spawn_blocking(move || grid::compose(samples))
        .await
        .context(FAILED)??;
    ensure!(jpeg.len() as u64 <= MAX_JPEG, FAILED);
    data["duration"] = json!(duration);
    data["has_audio"] = json!(has_audio);
    data["ffmpeg_available"] = true.into();
    if let Some(t) = request.at {
        data["requested_at_sec"] = json!(t);
    } else {
        data["start_sec"] = json!(request.start.unwrap_or(0.0));
        data["end_sec"] = json!(request.end.unwrap_or(duration));
    }
    if request.at.is_some()
        || request.start.is_some()
        || request.end.is_some()
        || request.frames.is_some()
    {
        data["transcribe_skipped"] = json!("visual_only");
    } else if !has_audio {
        data["transcribe_skipped"] = json!("no_audio");
    }
    let meta = json!({"returned":data["frames"]});
    let mut out = Output::new(data).with_meta(meta);
    out.images.push(jpeg);
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn bounded_uniform_samples_keep_endpoints_and_cuts() {
        assert_eq!(
            uniform(&[0, 10, 20, 30, 40, 50, 1000], 5),
            [0, 30, 40, 50, 1000]
        );
        for budget in 2..=MAX_TILES {
            for n in [1, 2, 20, 200] {
                let times: Vec<i64> = (0..n).map(|i| i * i).collect();
                let chosen = uniform(&times, budget);
                assert_eq!(chosen.len(), budget.min(times.len()));
                assert_eq!(chosen.first(), times.first());
                assert_eq!(chosen.last(), times.last());
                assert!(chosen.windows(2).all(|s| s[0] < s[1]));
                let mut scores = times.iter().map(|&t| (t, 0.0)).collect::<BTreeMap<_, _>>();
                let flash = times[times.len() / 2];
                scores.insert(flash, 10.0);
                let picks = candidates(&scores, budget, false);
                assert!(picks.contains(&flash) && picks.len() <= 3 * budget);
            }
        }
    }

    #[test]
    fn selectors_are_strict() {
        for args in [
            json!({"frames":true}),
            json!({"frames":1.5}),
            json!({"frames":1}),
            json!({"frames":17}),
            json!({"at_sec":-1}),
            json!({"at_sec":1,"frames":3}),
            json!({"at_sec":0,"start_sec":0}),
            json!({"end_sec":"1"}),
            json!({"start_sec":2,"end_sec":2}),
            json!({"at_sec":10}),
            json!({"start_sec":12}),
            json!({"end_sec":10.2}),
            json!({"end_sec":86401}),
        ] {
            assert!(
                Selection::parse(&args)
                    .and_then(|s| s.bounds(10.0))
                    .is_err(),
                "{args}"
            );
        }
    }
}
