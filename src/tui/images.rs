//! Images the person attaches to a prompt: from the clipboard, a file dragged into the terminal,
//! or `:image <path>`.

use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

use anyhow::{Context, Result, bail};
use base64::Engine;
use base64::engine::general_purpose::STANDARD as B64;

use crate::proto::{ImageData, now_ms};

/// Claude scales anything larger down to this, so sending more only costs time.
const MAX_EDGE: u32 = 1568;
/// The API caps an image at 5 MB, counted on the base64 text.
const MAX_BYTES: usize = 3_700_000;

const EXTENSIONS: [&str; 9] = [
    "png", "jpg", "jpeg", "gif", "webp", "heic", "tif", "tiff", "bmp",
];

pub struct Attachment {
    pub name: String,
    pub media_type: &'static str,
    pub bytes: Vec<u8>,
    pub size: Option<(u32, u32)>,
}

impl Attachment {
    pub fn label(&self) -> String {
        match self.size {
            Some((w, h)) => format!("{} {w}×{h}", self.name),
            None => self.name.clone(),
        }
    }

    pub fn wire(&self) -> ImageData {
        ImageData {
            name: self.name.clone(),
            media_type: self.media_type.into(),
            data: B64.encode(&self.bytes),
        }
    }
}

pub fn from_path(path: &Path) -> Result<Attachment> {
    let bytes = fs::read(path).with_context(|| format!("can't read {}", path.display()))?;
    let name = path
        .file_name()
        .map_or_else(|| "image".into(), |n| n.to_string_lossy().into_owned());
    let ext = path
        .extension()
        .map(|e| e.to_string_lossy().to_lowercase())
        .unwrap_or_default();
    prepare(bytes, name, &ext)
}

pub fn from_clipboard() -> Result<Attachment> {
    if !cfg!(target_os = "macos") {
        return prepare(linux_clipboard()?, "clipboard.png".into(), "png");
    }
    // A file copied in Finder comes through as a file URL; its PNG data would be the file's icon.
    let copied_file = Command::new("osascript")
        .args(["-e", "POSIX path of (the clipboard as «class furl»)"])
        .stderr(Stdio::null())
        .output();
    if let Ok(out) = copied_file
        && out.status.success()
    {
        let path = PathBuf::from(String::from_utf8_lossy(&out.stdout).trim());
        if is_image_path(&path) {
            return from_path(&path);
        }
    }
    let tmp = std::env::temp_dir().join(format!("booba-clipboard-{}.png", std::process::id()));
    let status = Command::new("osascript")
        .args([
            "-e",
            &format!(
                "set f to open for access POSIX file \"{}\" with write permission",
                tmp.display()
            ),
        ])
        .args([
            "-e",
            "set eof f to 0",
            "-e",
            "write (the clipboard as «class PNGf») to f",
            "-e",
            "close access f",
        ])
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status();
    let bytes = fs::read(&tmp).unwrap_or_default();
    let _ = fs::remove_file(&tmp);
    if !status.is_ok_and(|s| s.success()) || bytes.is_empty() {
        bail!("no image on the clipboard");
    }
    prepare(bytes, "clipboard.png".into(), "png")
}

fn linux_clipboard() -> Result<Vec<u8>> {
    let tries: [(&str, &[&str]); 2] = [
        ("wl-paste", &["--no-newline", "--type", "image/png"]),
        (
            "xclip",
            &["-selection", "clipboard", "-t", "image/png", "-o"],
        ),
    ];
    for (program, args) in tries {
        if let Ok(out) = Command::new(program)
            .args(args)
            .stderr(Stdio::null())
            .output()
            && out.status.success()
            && !out.stdout.is_empty()
        {
            return Ok(out.stdout);
        }
    }
    bail!("no image on the clipboard (reading it needs wl-paste or xclip)")
}

/// Dropping a file on a terminal pastes its path, escaped or quoted. Returns the paths when the
/// whole paste names image files.
pub fn pasted_paths(text: &str) -> Option<Vec<PathBuf>> {
    let text = text.trim();
    if text.is_empty() {
        return None;
    }
    let whole = expand(text.trim_matches(['\'', '"']));
    if is_image_path(&whole) && whole.is_file() {
        return Some(vec![whole]);
    }
    let paths: Vec<PathBuf> = split_words(text).iter().map(|w| expand(w)).collect();
    (!paths.is_empty() && paths.iter().all(|p| is_image_path(p) && p.is_file())).then_some(paths)
}

pub fn expand(word: &str) -> PathBuf {
    if let Some(rest) = word.strip_prefix("file://") {
        return PathBuf::from(percent_decode(rest));
    }
    if let Some(rest) = word.strip_prefix("~/")
        && let Some(home) = std::env::var_os("HOME")
    {
        return PathBuf::from(home).join(rest);
    }
    PathBuf::from(word)
}

/// Shell-style words. Splits only on ASCII whitespace: macOS screenshot names contain a narrow
/// no-break space.
fn split_words(text: &str) -> Vec<String> {
    let (mut words, mut word, mut quote, mut in_word) = (Vec::new(), String::new(), None, false);
    let mut chars = text.chars();
    while let Some(c) = chars.next() {
        match quote {
            Some(q) if c == q => quote = None,
            Some(_) => word.push(c),
            None => match c {
                '\'' | '"' => {
                    quote = Some(c);
                    in_word = true;
                }
                '\\' => {
                    word.extend(chars.next());
                    in_word = true;
                }
                ' ' | '\t' | '\n' | '\r' => {
                    if std::mem::take(&mut in_word) {
                        words.push(std::mem::take(&mut word));
                    }
                }
                _ => {
                    word.push(c);
                    in_word = true;
                }
            },
        }
    }
    if in_word {
        words.push(word);
    }
    words
}

fn percent_decode(s: &str) -> String {
    let (bytes, mut out, mut i) = (s.as_bytes(), Vec::new(), 0);
    let hex = |b: u8| (b as char).to_digit(16);
    while i < bytes.len() {
        if bytes[i] == b'%'
            && i + 2 < bytes.len()
            && let (Some(hi), Some(lo)) = (hex(bytes[i + 1]), hex(bytes[i + 2]))
        {
            out.push((hi * 16 + lo) as u8);
            i += 3;
        } else {
            out.push(bytes[i]);
            i += 1;
        }
    }
    String::from_utf8_lossy(&out).into_owned()
}

fn is_image_path(path: &Path) -> bool {
    path.extension()
        .is_some_and(|e| EXTENSIONS.contains(&e.to_string_lossy().to_lowercase().as_str()))
}

/// Converts what the API can't take and shrinks big screenshots (macOS `sips`).
fn prepare(mut bytes: Vec<u8>, name: String, ext: &str) -> Result<Attachment> {
    let macos = cfg!(target_os = "macos");
    let mut media = sniff(&bytes);
    if media.is_none() && macos {
        bytes = sips(&bytes, ext, &["-s", "format", "png"], "png")?;
        media = sniff(&bytes);
    }
    let Some(mut media) = media else {
        bail!("{name} is not a PNG, JPEG, GIF or WebP image")
    };
    if macos && media != "image/gif" {
        let ext = extension(media);
        if dimensions(&bytes, media).is_some_and(|(w, h)| w.max(h) > MAX_EDGE) {
            bytes = sips(&bytes, ext, &["-Z", &MAX_EDGE.to_string()], ext)?;
        }
        if bytes.len() > MAX_BYTES {
            bytes = sips(
                &bytes,
                ext,
                &["-s", "format", "jpeg", "-s", "formatOptions", "85"],
                "jpg",
            )?;
            media = "image/jpeg";
        }
    }
    if bytes.len() > MAX_BYTES {
        bail!(
            "{name} is {:.1} MB; images must be under {:.1} MB",
            bytes.len() as f64 / 1e6,
            MAX_BYTES as f64 / 1e6
        );
    }
    let size = dimensions(&bytes, media);
    Ok(Attachment {
        name,
        media_type: media,
        bytes,
        size,
    })
}

fn sips(bytes: &[u8], ext: &str, args: &[&str], out_ext: &str) -> Result<Vec<u8>> {
    let base =
        std::env::temp_dir().join(format!("booba-image-{}-{}", std::process::id(), now_ms()));
    let input = base.with_extension(format!("in.{}", if ext.is_empty() { "img" } else { ext }));
    let output = base.with_extension(format!("out.{out_ext}"));
    fs::write(&input, bytes)?;
    let ok = Command::new("sips")
        .args(args)
        .arg(&input)
        .arg("--out")
        .arg(&output)
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .is_ok_and(|s| s.success());
    let converted = fs::read(&output);
    let _ = fs::remove_file(&input);
    let _ = fs::remove_file(&output);
    match converted {
        Ok(out) if ok && !out.is_empty() => Ok(out),
        _ => bail!("could not convert the image (sips failed)"),
    }
}

fn sniff(b: &[u8]) -> Option<&'static str> {
    if b.starts_with(b"\x89PNG\r\n\x1a\n") {
        Some("image/png")
    } else if b.starts_with(&[0xFF, 0xD8, 0xFF]) {
        Some("image/jpeg")
    } else if b.starts_with(b"GIF87a") || b.starts_with(b"GIF89a") {
        Some("image/gif")
    } else if b.len() > 12 && &b[..4] == b"RIFF" && &b[8..12] == b"WEBP" {
        Some("image/webp")
    } else {
        None
    }
}

fn extension(media: &str) -> &'static str {
    match media {
        "image/jpeg" => "jpg",
        "image/gif" => "gif",
        "image/webp" => "webp",
        _ => "png",
    }
}

fn dimensions(b: &[u8], media: &str) -> Option<(u32, u32)> {
    let be16 =
        |i: usize| -> Option<u32> { Some(u16::from_be_bytes([*b.get(i)?, *b.get(i + 1)?]) as u32) };
    let be32 =
        |i: usize| -> Option<u32> { Some(u32::from_be_bytes(b.get(i..i + 4)?.try_into().ok()?)) };
    let le16 =
        |i: usize| -> Option<u32> { Some(u16::from_le_bytes([*b.get(i)?, *b.get(i + 1)?]) as u32) };
    match media {
        "image/png" => Some((be32(16)?, be32(20)?)),
        "image/gif" => Some((le16(6)?, le16(8)?)),
        "image/jpeg" => {
            let mut i = 2;
            while i + 9 < b.len() {
                if b[i] != 0xFF || b[i + 1] == 0xFF {
                    i += 1;
                    continue;
                }
                let marker = b[i + 1];
                if (0xC0..=0xCF).contains(&marker) && !matches!(marker, 0xC4 | 0xC8 | 0xCC) {
                    return Some((be16(i + 7)?, be16(i + 5)?));
                }
                i += 2 + be16(i + 2)? as usize;
            }
            None
        }
        _ => None,
    }
}
