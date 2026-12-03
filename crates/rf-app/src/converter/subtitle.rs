//! Text subtitle conversion between SRT, WebVTT, ASS/SSA, LRC, and plain TXT.

use std::fs;
use std::path::Path;

use anyhow::{Result, bail};

use super::text::decode_text_bytes;
use crate::t;

#[derive(Clone, Debug, PartialEq, Eq)]
struct SubtitleCue {
    start_ms: u64,
    end_ms: u64,
    text: String,
}

pub(crate) fn convert_subtitle(src: &Path, src_fmt: &str, target_id: &str, dest: &Path) -> Result<()> {
    let raw = fs::read(src)?;
    let text = decode_text_bytes(&raw);
    let cues = match src_fmt {
        "srt" => parse_srt(&text),
        "vtt" => parse_vtt(&text),
        "ass" => parse_ass(&text),
        "lrc" => parse_lrc(&text),
        _ => bail!("unsupported subtitle input: {src_fmt}"),
    };
    if cues.is_empty() {
        bail!("{}", t!("Altyazı girdisi bulunamadı"));
    }
    let rendered = match target_id {
        "srt" => write_srt(&cues),
        "vtt" => write_vtt(&cues),
        "ass" => write_ass(&cues),
        "lrc" => write_lrc(&cues),
        "txt" => cues.iter().map(|c| c.text.as_str()).collect::<Vec<_>>().join("\n") + "\n",
        _ => bail!("unsupported subtitle target: {target_id}"),
    };
    fs::write(dest, rendered.as_bytes())?;
    Ok(())
}

fn parse_hms_ms(s: &str) -> Option<u64> {
    let token = s.trim().split_whitespace().next()?;
    let norm = token.replace(',', ".");
    let parts: Vec<&str> = norm.split(':').collect();
    let (h, m, sec_part) = match parts.as_slice() {
        [h, m, s] => (h.parse::<u64>().ok()?, m.parse::<u64>().ok()?, *s),
        [m, s] => (0u64, m.parse::<u64>().ok()?, *s),
        _ => return None,
    };
    let (sec, ms) = match sec_part.split_once('.') {
        Some((s, frac)) => {
            let s = s.parse::<u64>().ok()?;
            let digits: String = frac.chars().take_while(|c| c.is_ascii_digit()).collect();
            let ms = match digits.len() {
                0 => 0,
                1 => digits.parse::<u64>().ok()? * 100,
                2 => digits.parse::<u64>().ok()? * 10,
                _ => digits[..3].parse::<u64>().ok()?,
            };
            (s, ms)
        }
        None => (sec_part.parse::<u64>().ok()?, 0),
    };
    Some(((h * 60 + m) * 60 + sec) * 1000 + ms)
}

fn parse_srt(text: &str) -> Vec<SubtitleCue> {
    let mut cues = Vec::new();
    let lines: Vec<&str> = text.lines().map(|l| l.trim_end_matches('\r')).collect();
    let mut i = 0;
    while i < lines.len() {
        if let Some((a, b)) = lines[i].split_once("-->") {
            if let (Some(start), Some(end)) = (parse_hms_ms(a), parse_hms_ms(b)) {
                i += 1;
                let mut body = Vec::new();
                while i < lines.len() && !lines[i].trim().is_empty() {
                    body.push(lines[i]);
                    i += 1;
                }
                let text = body.join("\n").trim().to_string();
                if !text.is_empty() {
                    cues.push(SubtitleCue { start_ms: start, end_ms: end.max(start), text });
                }
                continue;
            }
        }
        i += 1;
    }
    cues
}

fn parse_vtt(text: &str) -> Vec<SubtitleCue> {
    parse_srt(text)
}

fn strip_ass_tags(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let mut in_brace = false;
    for ch in s.chars() {
        if ch == '{' {
            in_brace = true;
        } else if ch == '}' {
            in_brace = false;
        } else if !in_brace {
            out.push(ch);
        }
    }
    out.replace("\\N", "\n").replace("\\n", "\n").replace("\\h", " ")
}

fn parse_ass(text: &str) -> Vec<SubtitleCue> {
    let mut cues = Vec::new();
    for raw in text.lines() {
        let line = raw.trim();
        let Some(rest) = line.strip_prefix("Dialogue:") else { continue };
        let parts: Vec<&str> = rest.splitn(10, ',').collect();
        if parts.len() < 10 {
            continue;
        }
        let (Some(start), Some(end)) = (parse_hms_ms(parts[1]), parse_hms_ms(parts[2])) else { continue };
        let body = strip_ass_tags(parts[9]).trim().to_string();
        if !body.is_empty() {
            cues.push(SubtitleCue { start_ms: start, end_ms: end.max(start), text: body });
        }
    }
    cues.sort_by_key(|c| c.start_ms);
    cues
}

fn parse_lrc(text: &str) -> Vec<SubtitleCue> {
    let mut entries: Vec<(u64, String)> = Vec::new();
    for raw in text.lines() {
        let mut rest = raw.trim();
        let mut times = Vec::new();
        while let Some(after_open) = rest.strip_prefix('[') {
            let Some((inside, tail)) = after_open.split_once(']') else { break };
            if let Some(ms) = parse_hms_ms(inside) {
                times.push(ms);
            }
            rest = tail.trim_start();
        }
        let lyric = rest.trim();
        if !times.is_empty() && !lyric.is_empty() {
            for t in times {
                entries.push((t, lyric.to_string()));
            }
        }
    }
    entries.sort_by_key(|(t, _)| *t);
    let mut cues = Vec::with_capacity(entries.len());
    for i in 0..entries.len() {
        let start = entries[i].0;
        let end = entries.get(i + 1).map(|(next, _)| (*next).max(start + 200)).unwrap_or(start + 3000);
        cues.push(SubtitleCue { start_ms: start, end_ms: end, text: entries[i].1.clone() });
    }
    cues
}

fn fmt_hms_ms(ms: u64, sep: char) -> String {
    let h = ms / 3_600_000;
    let m = (ms / 60_000) % 60;
    let s = (ms / 1_000) % 60;
    let frac = ms % 1_000;
    format!("{h:02}:{m:02}:{s:02}{sep}{frac:03}")
}

fn write_srt(cues: &[SubtitleCue]) -> String {
    let mut out = String::new();
    for (idx, c) in cues.iter().enumerate() {
        out.push_str(&format!(
            "{}\n{} --> {}\n{}\n\n",
            idx + 1,
            fmt_hms_ms(c.start_ms, ','),
            fmt_hms_ms(c.end_ms, ','),
            c.text
        ));
    }
    out
}

fn write_vtt(cues: &[SubtitleCue]) -> String {
    let mut out = String::from("WEBVTT\n\n");
    for c in cues {
        out.push_str(&format!(
            "{} --> {}\n{}\n\n",
            fmt_hms_ms(c.start_ms, '.'),
            fmt_hms_ms(c.end_ms, '.'),
            c.text
        ));
    }
    out
}

fn fmt_ass_time(ms: u64) -> String {
    let h = ms / 3_600_000;
    let m = (ms / 60_000) % 60;
    let s = (ms / 1_000) % 60;
    let cs = (ms % 1_000) / 10;
    format!("{h}:{m:02}:{s:02}.{cs:02}")
}

fn write_ass(cues: &[SubtitleCue]) -> String {
    let mut out = String::from(
        "[Script Info]\nScriptType: v4.00+\nPlayResX: 1920\nPlayResY: 1080\n\n\
         [V4+ Styles]\nFormat: Name, Fontname, Fontsize, PrimaryColour, SecondaryColour, OutlineColour, BackColour, Bold, Italic, Underline, StrikeOut, ScaleX, ScaleY, Spacing, Angle, BorderStyle, Outline, Shadow, Alignment, MarginL, MarginR, MarginV, Encoding\n\
         Style: Default,Arial,48,&H00FFFFFF,&H000000FF,&H00000000,&H64000000,0,0,0,0,100,100,0,0,1,2,0,2,20,20,30,1\n\n\
         [Events]\nFormat: Layer, Start, End, Style, Name, MarginL, MarginR, MarginV, Effect, Text\n",
    );
    for c in cues {
        let line = c.text.replace('\n', "\\N");
        out.push_str(&format!(
            "Dialogue: 0,{},{},Default,,0,0,0,,{line}\n",
            fmt_ass_time(c.start_ms),
            fmt_ass_time(c.end_ms)
        ));
    }
    out
}

fn write_lrc(cues: &[SubtitleCue]) -> String {
    let mut out = String::new();
    for c in cues {
        let total_min = c.start_ms / 60_000;
        let sec = (c.start_ms / 1_000) % 60;
        let cs = (c.start_ms % 1_000) / 10;
        for line in c.text.lines() {
            let trimmed = line.trim();
            if !trimmed.is_empty() {
                out.push_str(&format!("[{total_min:02}:{sec:02}.{cs:02}]{trimmed}\n"));
            }
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::AtomicBool;

    use super::super::formats::*;
    use super::super::{TempDirGuard, convert_file};
    use super::*;

    #[test]
    fn converts_subtitles_between_srt_vtt_ass_lrc_and_txt() {
        let dir = TempDirGuard::new("rf-conv-test-subs").unwrap();
        let srt_path = dir.path().join("clip.srt");
        fs::write(
            &srt_path,
            "1\n00:00:01,500 --> 00:00:04,000\nHello world!\n\n2\n00:00:05,250 --> 00:00:08,100\nSecond line\n",
        )
        .unwrap();
        let cancel = AtomicBool::new(false);

        let vtt = convert_file(&srt_path, "srt", T_VTT, &cancel).unwrap();
        let vtt_str = fs::read_to_string(&vtt[0]).unwrap();
        assert!(vtt_str.starts_with("WEBVTT") && vtt_str.contains("00:00:01.500 --> 00:00:04.000"));

        let ass = convert_file(&vtt[0], "vtt", T_ASS, &cancel).unwrap();
        let ass_str = fs::read_to_string(&ass[0]).unwrap();
        assert!(ass_str.contains("Dialogue: 0,0:00:01.50,0:00:04.00,Default"));

        let lrc = convert_file(&ass[0], "ass", T_LRC, &cancel).unwrap();
        let lrc_str = fs::read_to_string(&lrc[0]).unwrap();
        assert!(lrc_str.contains("[00:01.50]Hello world!"));

        let back_srt = convert_file(&lrc[0], "lrc", T_SRT, &cancel).unwrap();
        let back_str = fs::read_to_string(&back_srt[0]).unwrap();
        assert!(back_str.contains("Hello world!") && back_str.contains("Second line"));

        let txt = convert_file(&srt_path, "srt", T_TXT, &cancel).unwrap();
        assert_eq!(fs::read_to_string(&txt[0]).unwrap().trim(), "Hello world!\nSecond line");
    }
}
