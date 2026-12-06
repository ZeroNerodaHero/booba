//! Draws conversation images with whichever graphics protocol the terminal speaks.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::mpsc::{self, Receiver, Sender};
use std::thread;

use image::ImageReader;
use ratatui::layout::Size;
use ratatui_image::picker::cap_parser::QueryStdioOptions;
use ratatui_image::picker::{Picker, ProtocolType};
use ratatui_image::sliced::SlicedProtocol;
use ratatui_image::{FilterType, Resize};

pub struct Pictures {
    picker: Picker,
    entries: HashMap<PathBuf, Entry>,
    tx: Sender<Encoded>,
    rx: Receiver<Encoded>,
}

struct Entry {
    /// Pixel size from the file header.
    pixels: Result<(u32, u32), String>,
    shown: Option<(Size, SlicedProtocol)>,
    wanted: Option<Size>,
    encoding: bool,
    failed: Option<String>,
}

struct Encoded {
    path: PathBuf,
    size: Size,
    result: Result<SlicedProtocol, String>,
}

pub enum Picture<'a> {
    Ready(&'a SlicedProtocol),
    Loading,
    Failed(&'a str),
}

impl Pictures {
    /// Asks the terminal what it can draw, so it must run before anything reads input events.
    pub fn detect() -> Self {
        let mut options = QueryStdioOptions::default();
        let iterm = |var| std::env::var(var).is_ok_and(|v| v.contains("iTerm"));
        if iterm("TERM_PROGRAM") || iterm("LC_TERMINAL") {
            // iTerm2 can draw sixel too, but its own protocol keeps full color.
            options.blacklist_protocols = vec![ProtocolType::Sixel];
        }
        let mut picker =
            Picker::from_query_stdio_with_options(options).unwrap_or_else(|_| Picker::halfblocks());
        let forced = match std::env::var("BOOBA_IMAGE_PROTOCOL").as_deref() {
            Ok("kitty") => Some(ProtocolType::Kitty),
            Ok("iterm2") => Some(ProtocolType::Iterm2),
            Ok("sixel") => Some(ProtocolType::Sixel),
            Ok("halfblocks") => Some(ProtocolType::Halfblocks),
            _ => None,
        };
        if let Some(protocol) = forced {
            picker.set_protocol_type(protocol);
        }
        let (tx, rx) = mpsc::channel();
        Pictures {
            picker,
            entries: HashMap::new(),
            tx,
            rx,
        }
    }

    pub fn protocol(&self) -> &'static str {
        match self.picker.protocol_type() {
            ProtocolType::Kitty => "kitty graphics",
            ProtocolType::Iterm2 => "iTerm2 images",
            ProtocolType::Sixel => "sixel",
            ProtocolType::Halfblocks => "text blocks",
        }
    }

    fn entry(&mut self, path: &Path) -> &mut Entry {
        self.entries
            .entry(path.to_path_buf())
            .or_insert_with(|| Entry {
                pixels: ImageReader::open(path)
                    .and_then(|r| r.with_guessed_format())
                    .map_err(|e| e.to_string())
                    .and_then(|r| r.into_dimensions().map_err(|e| e.to_string())),
                shown: None,
                wanted: None,
                encoding: false,
                failed: None,
            })
    }

    /// The cells the image covers when it may use up to `max`. Images are never enlarged.
    pub fn size(&mut self, path: &Path, max: Size) -> Result<Size, String> {
        let font = self.picker.font_size();
        let (w, h) = self.entry(path).pixels.clone()?;
        let (fw, fh) = (f64::from(font.width.max(1)), f64::from(font.height.max(1)));
        let scale = (f64::from(max.width) * fw / f64::from(w.max(1)))
            .min(f64::from(max.height) * fh / f64::from(h.max(1)))
            .min(1.0);
        let cells = |px: u32, cell: f64, limit: u16| {
            ((f64::from(px) * scale / cell).ceil() as u16).clamp(1, limit.max(1))
        };
        Ok(Size::new(cells(w, fw, max.width), cells(h, fh, max.height)))
    }

    pub fn get(&mut self, path: &Path, size: Size) -> Picture<'_> {
        let entry = self.entry(path);
        if entry.pixels.is_ok()
            && entry.failed.is_none()
            && entry.shown.as_ref().map(|(s, _)| *s) != Some(size)
        {
            entry.wanted = Some(size);
            if !entry.encoding {
                self.encode(path);
            }
        }
        let entry = &self.entries[path];
        if let Err(e) = &entry.pixels {
            return Picture::Failed(e);
        }
        if let Some(e) = &entry.failed {
            return Picture::Failed(e);
        }
        match &entry.shown {
            // Keep showing the old size while the new one encodes, as long as it fits.
            Some((s, protocol)) if s.width <= size.width && s.height <= size.height => {
                Picture::Ready(protocol)
            }
            _ => Picture::Loading,
        }
    }

    fn encode(&mut self, path: &Path) {
        let Some(entry) = self.entries.get_mut(path) else {
            return;
        };
        let Some(size) = entry.wanted.take() else {
            return;
        };
        entry.encoding = true;
        let (picker, tx, path) = (self.picker.clone(), self.tx.clone(), path.to_path_buf());
        thread::spawn(move || {
            let result = ImageReader::open(&path)
                .and_then(|r| r.with_guessed_format())
                .map_err(|e| e.to_string())
                .and_then(|r| r.decode().map_err(|e| e.to_string()))
                .and_then(|image| {
                    SlicedProtocol::new_with_resize(
                        &picker,
                        image,
                        size,
                        Resize::Fit(Some(FilterType::Triangle)),
                    )
                    .map_err(|e| e.to_string())
                });
            let _ = tx.send(Encoded { path, size, result });
        });
    }

    /// Collects finished encodes. Returns whether anything new can be drawn.
    pub fn poll(&mut self) -> bool {
        let mut changed = false;
        while let Ok(done) = self.rx.try_recv() {
            changed = true;
            let Some(entry) = self.entries.get_mut(&done.path) else {
                continue;
            };
            entry.encoding = false;
            match done.result {
                Ok(protocol) => entry.shown = Some((done.size, protocol)),
                Err(e) => entry.failed = Some(e),
            }
            if entry.failed.is_none() && entry.wanted.is_some_and(|w| w != done.size) {
                self.encode(&done.path);
            }
        }
        changed
    }
}
