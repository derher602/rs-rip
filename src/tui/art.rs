//! Fetches covers in the background and keeps the latest ones ready to draw.

use std::collections::{HashMap, VecDeque};
use std::sync::mpsc::{self, Receiver, Sender};
use std::thread;
use std::time::{Duration, Instant};

use image::ImageFormat;
use ratatui::layout::Size;
use ratatui_image::picker::{Picker, ProtocolType};
use ratatui_image::picker::cap_parser::QueryStdioOptions;
use ratatui_image::protocol::Protocol;
use ratatui_image::{FilterType, Resize};

use crate::search;
use crate::settings::Covers;

/// The space a cover takes. Characters are about twice as tall as they are wide.
pub const SIZE: Size = Size { width: 28, height: 14 };
const MAX_KEPT: usize = 50;
/// How long the highlight has to stay put, so that scrolling doesn't fetch everything.
const REST: Duration = Duration::from_millis(150);
/// Terminals that can't show images may not answer at all.
const QUERY_TIMEOUT_MS: i32 = 500;

pub struct Art {
    /// What the terminal said it can show.
    detected: Picker,
    /// Set when the terminal answered that it can show images, but isn't one known to do so.
    distrusted: bool,
    picker: Picker,
    mode: Covers,
    /// Nothing is stored for covers that are on their way or could not be loaded.
    covers: HashMap<String, Option<Protocol>>,
    /// Addresses in `covers`, oldest first.
    order: VecDeque<String>,
    wanted: Option<(String, Instant)>,
    sender: Sender<(String, Option<Protocol>)>,
    receiver: Receiver<(String, Option<Protocol>)>,
}

impl Art {
    /// Asks the terminal what it can show, so call this before reading any keys.
    pub fn new(mode: Covers) -> Self {
        let options = QueryStdioOptions { timeout_ms: QUERY_TIMEOUT_MS, ..Default::default() };
        let mut detected = Picker::from_query_stdio_with_options(options)
            .unwrap_or_else(|_| Picker::halfblocks());
        let term = std::env::var("TERM").unwrap_or_default();
        let answer = detected.protocol_type();
        detected.set_protocol_type(trusted(answer, &term));
        let distrusted = detected.protocol_type() != answer;
        let (sender, receiver) = mpsc::channel();
        let (covers, order) = Default::default();
        let picker = detected.clone();
        let mut art = Self { detected, distrusted, picker, mode, covers, order, wanted: None, sender, receiver };
        art.set_mode(mode);
        art
    }

    /// Why covers look blocky, if they do.
    pub fn note(&self) -> Option<&'static str> {
        if self.picker.protocol_type() != ProtocolType::Halfblocks {
            return None;
        }
        Some(match self.mode {
            Covers::Off => return None,
            Covers::Blocks => "Blocky because Covers is set to Blocks in Ctrl+P.",
            Covers::Auto if self.distrusted => {
                "Blocky because this terminal can't draw sharp images properly. That's common \
                 in Konsole and over SSH. Ctrl+P → Covers"
            }
            Covers::Auto => "Blocky because this terminal can't show images. Ctrl+P → Covers",
        })
    }

    /// Switch how covers are drawn, forgetting the ones drawn the old way.
    pub fn set_mode(&mut self, mode: Covers) {
        if mode == self.mode && !self.covers.is_empty() {
            return;
        }
        self.mode = mode;
        self.picker = self.detected.clone();
        if mode == Covers::Blocks {
            self.picker.set_protocol_type(ProtocolType::Halfblocks);
        }
        self.covers.clear();
        self.order.clear();
    }

    /// The cover to draw, if it's here. Otherwise it's fetched once the highlight rests.
    pub fn get(&mut self, address: Option<&str>) -> Option<&Protocol> {
        for (address, cover) in self.receiver.try_iter() {
            if let Some(place) = self.covers.get_mut(&address) {
                *place = cover;
            }
        }
        let address = address.filter(|_| self.mode != Covers::Off);
        let Some(address) = address else {
            self.wanted = None;
            return None;
        };
        if self.wanted.as_ref().is_none_or(|(wanted, _)| wanted != address) {
            self.wanted = Some((address.to_string(), Instant::now()));
        }
        let has_rested = self.wanted.as_ref().is_some_and(|(_, since)| since.elapsed() >= REST);
        if has_rested && !self.covers.contains_key(address) {
            self.fetch(address.to_string());
        }
        self.covers.get(address)?.as_ref()
    }

    fn fetch(&mut self, address: String) {
        if self.order.len() >= MAX_KEPT
            && let Some(oldest) = self.order.pop_front()
        {
            self.covers.remove(&oldest);
        }
        self.covers.insert(address.clone(), None);
        self.order.push_back(address.clone());
        let (picker, sender) = (self.picker.clone(), self.sender.clone());
        thread::spawn(move || {
            let cover = search::cover(&address).and_then(|bytes| {
                let image = image::load_from_memory_with_format(&bytes, ImageFormat::Jpeg).ok()?;
                picker.new_protocol(image, SIZE, Resize::Scale(Some(FilterType::Triangle))).ok()
            });
            let _ = sender.send((address, cover));
        });
    }
}

/// The way of drawing that the terminal answered with, if the terminal is one known to draw it
/// properly. Others answer as if they could: Konsole says it knows kitty's way but shows
/// nothing, and its sixel images are broken. Over SSH, `TERM` is the only hint of which terminal
/// it is, so anything else gets blocks.
fn trusted(answer: ProtocolType, term: &str) -> ProtocolType {
    let is_trusted = match answer {
        ProtocolType::Kitty => term.contains("kitty") || term.contains("ghostty"),
        ProtocolType::Sixel => term.starts_with("foot") || term.contains("mlterm") || term.contains("wezterm"),
        // Only chosen from what the terminal says about itself.
        ProtocolType::Iterm2 | ProtocolType::Halfblocks => true,
    };
    if is_trusted { answer } else { ProtocolType::Halfblocks }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_trusted_terminals_get_images() {
        use ProtocolType::{Halfblocks, Kitty, Sixel};
        assert_eq!(trusted(Kitty, "xterm-256color"), Halfblocks, "Konsole over SSH");
        assert_eq!(trusted(Sixel, "xterm-256color"), Halfblocks);
        assert_eq!(trusted(Kitty, "xterm-kitty"), Kitty);
        assert_eq!(trusted(Kitty, "xterm-ghostty"), Kitty);
        assert_eq!(trusted(Sixel, "foot-extra"), Sixel);
        assert_eq!(trusted(Halfblocks, ""), Halfblocks);
    }
}
