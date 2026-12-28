use std::collections::HashMap;
use std::fs::File;
use std::io::{self, Read};
use std::path::Path;
use std::sync::Arc;

use egui::{FontData, FontDefinitions, FontFamily};
use memmap2::Mmap;
use system_fonts::{FontStyle, FoundFontSource, find_for_system_locale};
use ttf_parser::{RawFace, Tag, fonts_in_collection, name, name_id};

struct FontFile(FontData);

impl FontFile {
    fn load(path: &Path) -> io::Result<Self> {
        let mut options = File::options();
        options.read(true);
        #[cfg(windows)]
        {
            use std::os::windows::fs::OpenOptionsExt;
            options.share_mode(1);
        }
        let mut file = options.open(path)?;
        let info = file.metadata()?;
        #[cfg(unix)]
        let stable = {
            use std::os::unix::fs::MetadataExt;
            info.uid() == 0 && info.mode() & 0o022 == 0
        };
        #[cfg(not(unix))]
        let stable = cfg!(windows);
        if stable && let Ok(map) = unsafe { Mmap::map(&file) } {
            return Ok(Self(FontData::from_blob(Arc::new(map), 0)));
        }
        let mut bytes = Vec::with_capacity(info.len() as usize);
        file.read_to_end(&mut bytes)?;
        Ok(Self(FontData::from_owned(bytes)))
    }

    fn face(&self, family: &str) -> Option<FontData> {
        let mut data = self.0.clone();
        if let Some(count) = fonts_in_collection(data.bytes()) {
            data.index = (0..count).find(|&i| self.matches(i, family))?;
        }
        Some(data)
    }

    fn matches(&self, index: u32, family: &str) -> bool {
        let Ok(face) = RawFace::parse(self.0.bytes(), index) else {
            return false;
        };
        let table = face
            .table(Tag::from_bytes(b"name"))
            .and_then(name::Table::parse);
        let Some(table) = table else { return false };
        table.names.into_iter().any(|name| {
            use name_id::{FAMILY, TYPOGRAPHIC_FAMILY};
            let family_id = matches!(name.name_id, FAMILY | TYPOGRAPHIC_FAMILY);
            if !family_id || !name.is_unicode() {
                return false;
            }
            let units = name.name.as_chunks::<2>().0.iter().copied();
            units.map(u16::from_be_bytes).eq(family.encode_utf16())
        })
    }
}

pub(super) fn system() -> FontDefinitions {
    let mut files = HashMap::new();
    let mut fonts = FontDefinitions::empty();
    let mut order = Vec::new();
    let (_, _, found) = find_for_system_locale(FontStyle::Sans);
    for font in found {
        let data = match font.source {
            FoundFontSource::Path(path) => {
                let file = files
                    .entry(path)
                    .or_insert_with_key(|p| FontFile::load(p).ok());
                file.as_ref().and_then(|file| file.face(&font.family))
            }
            FoundFontSource::Bytes(bytes) => {
                let file = FontFile(FontData::from_blob(Arc::new(bytes), 0));
                file.face(&font.family)
            }
        };
        let Some(data) = data else { continue };
        order.push(font.key.clone());
        fonts.font_data.insert(font.key, Arc::new(data));
    }
    fonts.families.insert(FontFamily::Proportional, order);
    fonts
}
