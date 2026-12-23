//! Pixel work runs off the terminal thread. Screen coordinates belong to a
//! placement, never to the cache key. Only the visible rows of a Kitty
//! placement change as it passes through the viewport.
use super::{DynamicImage, ProtocolType, Rect, kitty};
use image::imageops::FilterType;
use ratatui_image::protocol::{iterm2::Iterm2, sixel::Sixel};
use std::{
    collections::VecDeque,
    io,
    sync::{Arc, OnceLock},
};
use tokio::sync::{Notify, Semaphore};

#[derive(Clone, PartialEq, Eq)]
pub(super) struct Raster {
    pub key: String,
    pub source: (u32, u32, u32, u32),
    pub cells: (u16, u16),
    pub size: (u16, u16),
}

pub(super) enum Encoded {
    Kitty(kitty::Picture),
    Inline(String),
}

impl Raster {
    fn encode(&self, img: &DynamicImage, kind: ProtocolType, tmux: bool) -> Option<Encoded> {
        let (x, y, width, height) = self.source;
        let (cols, rows) = self.size;
        let area = Rect::new(0, 0, cols, rows);
        let crop = img.crop_imm(x, y, width, height);
        let pixels = crop.resize_exact(
            u32::from(cols) * u32::from(self.cells.0),
            u32::from(rows) * u32::from(self.cells.1),
            FilterType::Triangle,
        );
        // Picker::from_fontsize can change tmux settings. Use the encoders directly.
        Some(match kind {
            ProtocolType::Kitty => Encoded::Kitty(kitty::Picture::new(pixels, area, tmux).ok()?),
            ProtocolType::Sixel => Encoded::Inline(Sixel::new(pixels, area, false).ok()?.data),
            ProtocolType::Iterm2 => Encoded::Inline(Iterm2::new(pixels, area, false).ok()?.data),
            ProtocolType::Halfblocks => return None,
        })
    }
}

type Job = Arc<OnceLock<Option<Arc<Encoded>>>>;
pub(super) struct Cache {
    entries: VecDeque<(Raster, Job)>,
    used: usize,
    workers: Arc<Semaphore>,
    pub ready: Arc<Notify>,
}

impl Default for Cache {
    fn default() -> Self {
        Self {
            entries: VecDeque::new(),
            used: 0,
            workers: Arc::new(Semaphore::new(2)),
            ready: Arc::default(),
        }
    }
}

impl Cache {
    pub fn clear(&mut self) {
        self.entries.clear();
        self.used = 0;
    }

    // Keep the most recent eight entries, or the entire last frame when it
    // had more. Evicting a still-visible job would wake and requeue it forever.
    pub fn begin_frame(&mut self) {
        // Large Sixel and iTerm2 payloads can dwarf the source image.
        let mut bytes = 0;
        let keep = self
            .entries
            .iter()
            .rev()
            .take(8)
            .take_while(|(_, job)| {
                if let Some(Some(image)) = job.get()
                    && let Encoded::Inline(data) = image.as_ref()
                {
                    bytes += data.capacity();
                }
                bytes <= 64 * 1024 * 1024
            })
            .count();
        let excess = self.entries.len().saturating_sub(self.used.max(keep));
        self.entries.drain(..excess);
        self.used = 0;
    }

    pub fn get(
        &mut self,
        raster: Raster,
        img: Arc<DynamicImage>,
        kind: ProtocolType,
        tmux: bool,
    ) -> Option<Arc<Encoded>> {
        if let Some(index) = self.entries.iter().position(|(id, _)| *id == raster) {
            if index < self.entries.len() - self.used {
                self.used += 1;
            }
            let entry = self.entries.remove(index).unwrap();
            let result = entry.1.get().cloned().flatten();
            self.entries.push_back(entry);
            return result;
        }
        // A completion wakes the UI. Retry only still-visible work then,
        // instead of building a queue of obsolete scroll/resize positions.
        let permit = self.workers.clone().try_acquire_owned().ok()?;
        let job = Job::default();
        self.used += 1;
        self.entries.push_back((raster.clone(), job.clone()));
        let ready = self.ready.clone();
        tokio::spawn(async move {
            let result = tokio::task::spawn_blocking(move || {
                let _permit = permit;
                raster.encode(&img, kind, tmux).map(Arc::new)
            })
            .await
            .unwrap_or_default();
            let _ = job.set(result);
            ready.notify_one();
        });
        None
    }
}

#[derive(Clone)]
pub(super) struct Placement {
    pub image: Arc<Encoded>,
    pub area: Rect,
    pub first: u16,
}

impl Placement {
    pub fn same(&self, other: &Self) -> bool {
        self.area == other.area
            && self.first == other.first
            && Arc::ptr_eq(&self.image, &other.image)
    }

    pub fn draw(&self, out: &mut impl io::Write) -> io::Result<()> {
        match &*self.image {
            Encoded::Kitty(pic) => pic.draw(out, self.area, self.first),
            Encoded::Inline(data) => {
                write!(out, "\x1b[{};{}H", self.area.y + 1, self.area.x + 1)?;
                out.write_all(data.as_bytes())
            }
        }
    }
}
