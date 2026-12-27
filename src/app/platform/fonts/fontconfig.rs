//! Installed families on Linux and FreeBSD, read from fontconfig through a collection of
//! the app's own: one family by name for a launch, and every family for the font pickers.
//!
//! Rune's `installed_families` reads the same collection type, but only whole, and under
//! the lock every one of its font lookups takes. With 3,000 faces that read takes 1.6 s
//! warm and 3.7 s cold (#524): before the window opened when a launch waited for it, and
//! with the window's first frame waiting behind it when a thread read it meanwhile. Here a
//! launch resolves only the families it names, and the pickers' thread reads the rest
//! without holding anything the window needs. What is listed of a family is what Rune
//! lists (`the_families_listed_are_the_ones_rune_lists` holds the two together).
use rune::text::parley::fontique::{
    Collection, CollectionOptions, FamilyInfo, FontInfo, SourceKind,
};
use std::{
    io::{Read, Seek, SeekFrom},
    sync::{Mutex, OnceLock},
};

/// A family as the pickers list it, with the weights the grid's bold is chosen from.
#[derive(Debug, PartialEq, Eq)]
pub(super) struct Listed {
    pub name: String,
    pub mono: bool,
    pub weights: Vec<u16>,
}

/// Every installed family, once [`all`] has read them.
static LIST: OnceLock<Vec<Listed>> = OnceLock::new();

/// What [`named`] keeps until the list has been read.
struct Asked {
    /// fontconfig's family names, each family resolved when it is first asked for.
    system: Option<Collection>,
    /// The families found, each kept once for the life of the process.
    found: Vec<(&'static str, &'static [u16])>,
}

static ASKED: Mutex<Asked> = Mutex::new(Asked {
    system: None,
    found: Vec::new(),
});

/// fontconfig's families, none of them resolved yet: a few milliseconds.
pub(super) fn system() -> Collection {
    Collection::new(CollectionOptions {
        shared: false,
        system_fonts: true,
    })
}

/// The installed family called `name`, whatever its case: its own spelling and its
/// weights. Until every family has been listed this resolves only the one asked for.
pub fn named(name: &str) -> Option<(&'static str, &'static [u16])> {
    if let Some(list) = LIST.get() {
        return list
            .iter()
            .find(|family| family.name.eq_ignore_ascii_case(name))
            .map(|family| (family.name.as_str(), family.weights.as_slice()));
    }
    let mut asked = ASKED
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    let known = asked
        .found
        .iter()
        .find(|(known, _)| known.eq_ignore_ascii_case(name));
    if let Some(family) = known {
        return Some(*family);
    }
    let family = ask(asked.system.get_or_insert_with(system), name);
    if LIST.get().is_some() {
        // Listed meanwhile: the list answers from now on.
        asked.system = None;
    }
    let (name, weights) = family?;
    let family: (&'static str, &'static [u16]) = (
        Box::leak(name.into_boxed_str()),
        Box::leak(weights.into_boxed_slice()),
    );
    asked.found.push(family);
    Some(family)
}

/// Every installed family and whether it is monospaced, read once per process: each family
/// is resolved through fontconfig and one of its files opened, so this is for a thread
/// that can wait. It reads through a collection of its own and keeps [`named`] answering.
pub fn all() -> impl Iterator<Item = (&'static str, bool)> {
    LIST.get_or_init(|| {
        let list = list(&mut system());
        ASKED
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .system = None;
        list
    })
    .iter()
    .map(|family| (family.name.as_str(), family.mono))
}

/// Whether [`all`] has read every family, for tests of what a launch reads.
#[cfg(all(test, target_os = "linux"))]
pub fn listed_yet() -> bool {
    LIST.get().is_some()
}

/// The family of `system` called `name`, resolving only that one. Another name of one of a
/// family's faces ("Inter Medium" for Inter) is not the family: no list has it.
pub(super) fn ask(system: &mut Collection, name: &str) -> Option<(String, Vec<u16>)> {
    let family = system.family_id(name).and_then(|id| system.family(id))?;
    let listed = shown(family.name()).filter(|listed| listed.eq_ignore_ascii_case(name))?;
    Some((listed.to_owned(), weights(&family)))
}

/// Every family of `system`, each resolved. fontconfig's names are one family each
/// whatever their case, so none is listed twice.
pub(super) fn list(system: &mut Collection) -> Vec<Listed> {
    let ids: Vec<_> = system.family_ids().collect();
    let mut families = Vec::with_capacity(ids.len());
    for id in ids {
        let Some(family) = system.family(id) else {
            continue;
        };
        let Some(name) = shown(family.name()) else {
            continue;
        };
        families.push(Listed {
            name: name.to_owned(),
            mono: family
                .default_font()
                .or_else(|| family.fonts().first())
                .is_some_and(fixed_pitch),
            weights: weights(&family),
        });
    }
    families
}

/// A family's name as it is listed, trimmed; none for a blank name or one of the system's
/// hidden families.
fn shown(family: &str) -> Option<&str> {
    let family = family.trim();
    (!family.is_empty() && !family.starts_with('.')).then_some(family)
}

/// The weights listed for `family`: each face's own, and every hundred a `wght` axis
/// covers, within 100 to 900, sorted, each once.
fn weights(family: &FamilyInfo) -> Vec<u16> {
    let mut weights = Vec::with_capacity(family.fonts().len());
    for font in family.fonts() {
        let weight = font.weight().value();
        weights.push(if weight.is_finite() {
            weight.round().clamp(100., 900.) as u16
        } else {
            400
        });
        let axis = font
            .axes()
            .iter()
            .find(|axis| axis.tag.to_be_bytes() == *b"wght");
        if let Some(axis) = axis
            && axis.min.is_finite()
            && axis.max.is_finite()
            && axis.max > axis.min
        {
            weights.extend(
                (100..=900)
                    .step_by(100)
                    .filter(|step| (axis.min..=axis.max).contains(&f32::from(*step))),
            );
        }
    }
    weights.sort_unstable();
    weights.dedup();
    if weights.is_empty() {
        weights.push(400);
    }
    weights
}

/// Whether the face is marked fixed-pitch in its font file.
fn fixed_pitch(font: &FontInfo) -> bool {
    match &font.source().kind {
        SourceKind::Memory(data) => {
            marked_fixed_pitch(&mut std::io::Cursor::new(data.as_ref()), font.index())
        }
        SourceKind::Path(path) => std::fs::File::open(path)
            .ok()
            .and_then(|mut file| marked_fixed_pitch(&mut file, font.index())),
    }
    .unwrap_or(false)
}

/// Whether face `index` of an SFNT file or collection says it is fixed-pitch: in `post`
/// (`isFixedPitch`), or by its PANOSE numbers in `OS/2` (Latin text, monospaced). Reads the
/// table directory and those two fields; None when the file is not such a font.
fn marked_fixed_pitch(file: &mut (impl Read + Seek), index: u32) -> Option<bool> {
    let be32 = |bytes: &[u8]| u32::from_be_bytes([bytes[0], bytes[1], bytes[2], bytes[3]]);
    let mut read = |at: Option<u64>, buffer: &mut [u8]| {
        if let Some(at) = at {
            file.seek(SeekFrom::Start(at)).ok()?;
        }
        file.read_exact(buffer).ok()
    };
    let mut tag = [0; 4];
    read(None, &mut tag)?;
    let face = if &tag == b"ttcf" {
        let mut header = [0; 8];
        read(None, &mut header)?;
        if index >= be32(&header[4..]) {
            return None;
        }
        let mut offset = [0; 4];
        read(Some(12 + u64::from(index) * 4), &mut offset)?;
        u64::from(be32(&offset))
    } else if index == 0 {
        0
    } else {
        return None;
    };
    let mut header = [0; 12];
    read(Some(face), &mut header)?;
    if !matches!(&header[..4], [0, 1, 0, 0] | b"OTTO" | b"true" | b"typ1") {
        return None;
    }
    let tables = usize::from(u16::from_be_bytes([header[4], header[5]]));
    if tables == 0 || tables > 1024 {
        return None;
    }
    let mut records = vec![0; tables * 16];
    read(None, &mut records)?;
    let table = |tag: &[u8; 4], least: u32| {
        records
            .as_chunks::<16>()
            .0
            .iter()
            .rfind(|record| &record[..4] == tag)
            .filter(|record| be32(&record[12..]) >= least)
            .map(|record| u64::from(be32(&record[8..])))
    };
    if let Some(post) = table(b"post", 16) {
        let mut fixed = [0; 4];
        if read(Some(post + 12), &mut fixed).is_some() && be32(&fixed) != 0 {
            return Some(true);
        }
    }
    if let Some(os2) = table(b"OS/2", 42) {
        let mut panose = [0; 10];
        if read(Some(os2 + 32), &mut panose).is_some() && panose[0] == 2 && panose[3] == 9 {
            return Some(true);
        }
    }
    Some(false)
}
