use std::{
    cmp::Reverse,
    collections::BinaryHeap,
    fs::File,
    io::{self, BufWriter, Write},
    ops::Range,
    sync::Arc,
};

use fst::{Automaton, IntoStreamer, Map, MapBuilder, Streamer};
use levenshtein_automata::{DFA, Distance, SINK_STATE};
use memmap2::Mmap;
use rayon::prelude::*;

use super::{
    Completion, FAME_WINDOW, MIN_AUTOCOMPLETE_QUERY_CHARS, PLACE_SHORT_FORMS,
    TextAutocompleteOptions, TextSearchHit, TextSearcher, allowed_edits, autocomplete_query_tokens,
    highlight, is_of_kinds, name_starts_as, reach, search_key, typed_width, without_kind_words,
    without_words_of_kind,
};
use crate::{
    container::{Bytes, Container},
    error::{Error, Result},
    extsort::{ExternalSorter, Scratch, ScratchFile, Spill, Spool},
    memory::Budget,
    pack::{self, RowIndex},
    parse::lattice::{automaton_builder, other_forms},
    util::{
        codec::{get_str, get_u64, put_str, put_u64, read_u64_le},
        geo::haversine_m,
    },
};

pub(crate) const SECTION: &str = "places/famed";
const VERSION: u32 = 1;
const LABEL: &str = "famed";
const BLOCKS_PER_THREAD: u64 = 64;
const PARTS: usize = 8;
const NEAR_WORDS: usize = 32;

#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
struct Subject {
    fame: Reverse<u8>,
    record: RowIndex,
    own: u64,
    names: Vec<Vec<String>>,
}

impl Subject {
    fn of(importance: u8, record: RowIndex, own: &[&str], other: &[&str]) -> Option<Self> {
        let words = |name: &&str| {
            search_key(name).map_or_else(Vec::new, |key| autocomplete_query_tokens(&key))
        };
        let mut names: Vec<Vec<String>> = Vec::new();
        names.extend(own.first().map(words));
        for name in own.iter().skip(1).map(words) {
            if !name.is_empty() && !names.contains(&name) {
                names.push(name);
            }
        }
        let own = names.len() as u64;
        for name in other.iter().map(words) {
            if !name.is_empty() && !names.contains(&name) {
                names.push(name);
            }
        }
        names.iter().any(|name| !name.is_empty()).then_some(Self {
            fame: Reverse(importance),
            record,
            own,
            names,
        })
    }
}

impl Spill for Subject {
    fn encode(&self, out: &mut Vec<u8>) {
        out.push(self.fame.0);
        put_u64(out, self.record);
        put_u64(out, self.own);
        put_u64(out, self.names.len() as u64);
        for name in &self.names {
            put_u64(out, name.len() as u64);
            for word in name {
                put_str(out, word);
            }
        }
    }

    fn decode(input: &mut &[u8]) -> Result<Self> {
        let (fame, rest) = input
            .split_first()
            .ok_or(Error::Decode("a spilled famed subject is truncated"))?;
        let fame = Reverse(*fame);
        *input = rest;
        let record = get_u64(input)?;
        let own = get_u64(input)?;
        let mut names = Vec::new();
        for _ in 0..get_u64(input)? {
            let mut name = Vec::new();
            for _ in 0..get_u64(input)? {
                name.push(get_str(input)?.to_string());
            }
            names.push(name);
        }
        Ok(Self {
            fame,
            record,
            own,
            names,
        })
    }

    fn resident_bytes(&self) -> usize {
        let word = std::mem::size_of::<String>();
        std::mem::size_of::<Self>()
            + self
                .names
                .iter()
                .map(|name| {
                    std::mem::size_of::<Vec<String>>()
                        + name.iter().map(|text| word + text.len()).sum::<usize>()
                })
                .sum::<usize>()
    }
}

#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
struct Posting {
    word: String,
    subject: u32,
}

impl Spill for Posting {
    fn encode(&self, out: &mut Vec<u8>) {
        put_str(out, &self.word);
        put_u64(out, u64::from(self.subject));
    }

    fn decode(input: &mut &[u8]) -> Result<Self> {
        let word = get_str(input)?.to_string();
        let subject = u32::try_from(get_u64(input)?)
            .map_err(|_| Error::Decode("a spilled famed posting is out of range"))?;
        Ok(Self { word, subject })
    }

    fn resident_bytes(&self) -> usize {
        std::mem::size_of::<Self>() + self.word.len()
    }
}

pub fn add_to(
    sealed: &mut pack::SealedPack,
    scratch: &Arc<Scratch>,
    memory: &Arc<Budget>,
    share_bytes: usize,
) -> Result<()> {
    let section = {
        let pack = pack::Reader::open(sealed.path())?;
        let mut subjects = ExternalSorter::new(scratch, LABEL, memory, share_bytes);
        let blocks = pack.records().block_count();
        let round = rayon::current_num_threads() as u64 * BLOCKS_PER_THREAD;
        for first in (0..blocks).step_by(round.max(1) as usize) {
            let read = (first..(first + round).min(blocks))
                .into_par_iter()
                .map(|block| block_subjects(&pack, block))
                .collect::<Result<Vec<_>>>()?;
            for subject in read.into_iter().flatten() {
                subjects.push(subject)?;
            }
        }
        let postings = ExternalSorter::new(scratch, "famed-postings", memory, share_bytes);
        write(scratch, subjects.finish()?, postings)?
    };
    sealed.add_section_files(&[(SECTION, VERSION, section.path().to_path_buf())])
}

fn block_subjects(pack: &pack::Reader, block: u64) -> Result<Vec<Subject>> {
    let records = pack.records();
    let mut famed = Vec::new();
    records.block_points(block, |id, layer, _, _, _| {
        if reach::is_famed(layer.as_str()) {
            famed.push(id);
        }
        Ok(())
    })?;
    let mut subjects = Vec::new();
    for id in famed {
        let importance = records
            .prominence(id)?
            .map_or(0, |prominence| prominence.importance);
        if importance == 0 {
            continue;
        }
        let names = records.names(id)?;
        let own = names
            .first()
            .map(String::as_str)
            .into_iter()
            .chain(pack.language_names(id))
            .collect::<Vec<_>>();
        let other = names.iter().skip(1).map(String::as_str).collect::<Vec<_>>();
        subjects.extend(Subject::of(importance, id, &own, &other));
    }
    Ok(subjects)
}

fn finished(writer: BufWriter<ScratchFile>) -> Result<ScratchFile> {
    writer
        .into_inner()
        .map_err(|error| Error::Io(error.into_error()))
}

fn part(scratch: &Arc<Scratch>, name: &str) -> Result<BufWriter<ScratchFile>> {
    Ok(BufWriter::new(ScratchFile::create(
        scratch,
        LABEL,
        &format!("famed.{name}"),
    )?))
}

fn write(
    scratch: &Arc<Scratch>,
    subjects: impl Iterator<Item = Result<Subject>>,
    mut postings: ExternalSorter<Posting>,
) -> Result<ScratchFile> {
    let mut held = Spool::create(scratch, LABEL)?;
    let mut importance = part(scratch, "importance")?;
    let mut count = 0u32;
    for subject in subjects {
        let subject = subject?;
        let mut words = subject.names.iter().flatten().collect::<Vec<_>>();
        words.sort_unstable();
        words.dedup();
        for word in words {
            postings.push(Posting {
                word: word.clone(),
                subject: count,
            })?;
        }
        importance.write_all(&[subject.fame.0])?;
        held.write(&subject)?;
        count = count
            .checked_add(1)
            .ok_or_else(|| Error::Inconsistent("more famed subjects than a u32 holds".into()))?;
    }

    let mut words = MapBuilder::new(part(scratch, "words")?)?;
    let mut word_starts = part(scratch, "word_starts")?;
    let mut word_text = part(scratch, "word_text")?;
    let mut posting_starts = part(scratch, "posting_starts")?;
    let mut posted = part(scratch, "postings")?;
    let (mut word_count, mut text_at, mut posted_at) = (0u64, 0u64, 0u64);
    let mut current: Option<(String, u32)> = None;
    let mut bytes = Vec::new();
    for posting in postings.finish()? {
        let Posting { word, subject } = posting?;
        let after = match &current {
            Some((held, last)) if *held == word => Some(*last),
            _ => None,
        };
        if after.is_none() {
            words.insert(&word, word_count)?;
            word_starts.write_all(&text_at.to_le_bytes())?;
            posting_starts.write_all(&posted_at.to_le_bytes())?;
            word_text.write_all(word.as_bytes())?;
            text_at += word.len() as u64;
            word_count += 1;
        }
        bytes.clear();
        put_u64(&mut bytes, u64::from(subject - after.unwrap_or(0)));
        posted.write_all(&bytes)?;
        posted_at += bytes.len() as u64;
        current = Some((word, subject));
    }
    word_starts.write_all(&text_at.to_le_bytes())?;
    posting_starts.write_all(&posted_at.to_le_bytes())?;
    let words = finished(words.into_inner()?)?;

    let mut subject_starts = part(scratch, "subject_starts")?;
    let mut subjects = part(scratch, "subjects")?;
    let mut subject_at = 0u64;
    {
        let ids = match words.bytes() {
            0 => None,
            // SAFETY: a scratch file of this build, written and closed, that
            // no one writes while it is mapped.
            _ => Some(Map::new(unsafe { Mmap::map(&File::open(words.path())?) }?)?),
        };
        for subject in held.into_reader()? {
            let subject = subject?;
            subject_starts.write_all(&subject_at.to_le_bytes())?;
            bytes.clear();
            put_u64(&mut bytes, subject.record);
            put_u64(&mut bytes, subject.own);
            put_u64(&mut bytes, subject.names.len() as u64);
            for name in &subject.names {
                put_u64(&mut bytes, name.len() as u64);
                for word in name {
                    let id = ids
                        .as_ref()
                        .and_then(|ids| ids.get(word))
                        .ok_or_else(|| Error::Inconsistent("a famed word has no id".into()))?;
                    put_u64(&mut bytes, id);
                }
            }
            subjects.write_all(&bytes)?;
            subject_at += bytes.len() as u64;
        }
        subject_starts.write_all(&subject_at.to_le_bytes())?;
    }

    let parts = [
        words,
        finished(word_starts)?,
        finished(word_text)?,
        finished(posting_starts)?,
        finished(posted)?,
        finished(subject_starts)?,
        finished(subjects)?,
        finished(importance)?,
    ];
    let mut section = part(scratch, "section")?;
    for part in &parts {
        section.write_all(&part.bytes().to_le_bytes())?;
    }
    for part in &parts {
        io::copy(&mut File::open(part.path())?, &mut section)?;
    }
    finished(section)
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(crate) struct Typed {
    pub(crate) exact: Vec<u32>,
    pub(crate) starting: Range<u32>,
}

impl Typed {
    pub(crate) fn holds(&self, word: u32) -> bool {
        self.starting.contains(&word) || self.exact.contains(&word)
    }

    fn is_empty(&self) -> bool {
        self.exact.is_empty() && self.starting.is_empty()
    }
}

#[derive(Debug, Clone, Default)]
pub(crate) struct Names {
    pub(crate) record: RowIndex,
    pub(crate) own: usize,
    words: Vec<u32>,
    ends: Vec<usize>,
}

impl Names {
    pub(crate) fn iter(&self) -> impl Iterator<Item = &[u32]> {
        self.ends.iter().enumerate().map(|(at, end)| {
            let start = at.checked_sub(1).map_or(0, |before| self.ends[before]);
            &self.words[start..*end]
        })
    }

    pub(crate) fn has_in_a_row(&self, head: &[u32], last: &Typed) -> bool {
        self.iter().any(|name| {
            name.windows(head.len() + 1)
                .any(|run| run[..head.len()] == *head && last.holds(run[head.len()]))
        })
    }

    pub(crate) fn has_all(&self, typed: &[&Typed]) -> bool {
        typed
            .iter()
            .all(|typed| self.words.iter().any(|word| typed.holds(*word)))
    }
}

struct Near<'a>(&'a DFA);

impl Automaton for Near<'_> {
    type State = u32;

    fn start(&self) -> u32 {
        self.0.initial_state()
    }

    fn is_match(&self, state: &u32) -> bool {
        matches!(self.0.distance(*state), Distance::Exact(_))
    }

    fn can_match(&self, state: &u32) -> bool {
        *state != SINK_STATE
    }

    fn accept(&self, state: &u32, byte: u8) -> u32 {
        self.0.transition(*state, byte)
    }
}

struct Cursor<'a> {
    rest: &'a [u8],
    last: u32,
}

pub struct Famed {
    words: Map<Bytes>,
    word_starts: Bytes,
    word_text: Bytes,
    posting_starts: Bytes,
    postings: Bytes,
    subject_starts: Bytes,
    subjects: Bytes,
    importance: Bytes,
    records: u64,
}

impl std::fmt::Debug for Famed {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("Famed")
            .field("words", &self.words.len())
            .field("subjects", &self.importance.len())
            .finish_non_exhaustive()
    }
}

fn corrupt(detail: &str) -> Error {
    Error::Inconsistent(format!("{SECTION} {detail}"))
}

impl Famed {
    pub fn open(container: &Container, records: u64) -> Result<Option<Self>> {
        if !container.sections().contains_key(SECTION) {
            return Ok(None);
        }
        let bytes = container.section(SECTION, VERSION)?;
        let mut at = PARTS * 8;
        let mut parts = Vec::with_capacity(PARTS);
        for part in 0..PARTS {
            let len = read_u64_le(&bytes, part * 8).ok_or_else(|| {
                corrupt(&format!(
                    "is {} bytes, too few to hold its sizes",
                    bytes.len()
                ))
            })?;
            let end = usize::try_from(len)
                .ok()
                .and_then(|len| at.checked_add(len))
                .filter(|end| *end <= bytes.len())
                .ok_or_else(|| {
                    corrupt(&format!(
                        "says part {part} takes {len} bytes, more than its {} bytes can hold",
                        bytes.len()
                    ))
                })?;
            parts.push(bytes.slice(at..end));
            at = end;
        }
        if at != bytes.len() {
            return Err(corrupt(&format!(
                "has {} bytes after its last part",
                bytes.len() - at
            )));
        }
        let [
            words,
            word_starts,
            word_text,
            posting_starts,
            postings,
            subject_starts,
            subjects,
            importance,
        ]: [Bytes; PARTS] = parts
            .try_into()
            .map_err(|_| corrupt("holds the wrong number of parts"))?;
        let words =
            Map::new(words).map_err(|error| corrupt(&format!("has unreadable words, {error}")))?;
        let held = (words.len() as u64 + 1) * 8;
        if word_starts.len() as u64 != held || posting_starts.len() as u64 != held {
            return Err(corrupt(&format!(
                "holds {} words, but its word tables are {} and {} bytes",
                words.len(),
                word_starts.len(),
                posting_starts.len()
            )));
        }
        if subject_starts.len() as u64 != (importance.len() as u64 + 1) * 8 {
            return Err(corrupt(&format!(
                "holds {} subjects, but its subject table is {} bytes",
                importance.len(),
                subject_starts.len()
            )));
        }
        Ok(Some(Self {
            words,
            word_starts,
            word_text,
            posting_starts,
            postings,
            subject_starts,
            subjects,
            importance,
            records,
        }))
    }

    fn span<'a>(starts: &Bytes, of: &'a Bytes, at: u64, what: &str) -> Result<&'a [u8]> {
        let bound = |at: u64| {
            usize::try_from(at)
                .ok()
                .and_then(|at| read_u64_le(starts, at.checked_mul(8)?))
                .and_then(|bound| usize::try_from(bound).ok())
        };
        bound(at)
            .zip(bound(at + 1))
            .and_then(|(start, end)| of.get(start..end))
            .ok_or_else(|| corrupt(&format!("has no {what} {at}")))
    }

    pub(crate) fn word_id(&self, word: &str) -> Option<u32> {
        self.words.get(word).and_then(|id| u32::try_from(id).ok())
    }

    pub(crate) fn starting(&self, prefix: &str) -> Range<u32> {
        let first = |from: &[u8]| {
            self.words
                .range()
                .ge(from)
                .into_stream()
                .next()
                .map_or(self.words.len() as u64, |(_, id)| id) as u32
        };
        let mut after = prefix.as_bytes().to_vec();
        after.push(u8::MAX);
        first(prefix.as_bytes())..first(&after)
    }

    pub(crate) fn word(&self, id: u32) -> Result<&str> {
        let bytes = Self::span(&self.word_starts, &self.word_text, u64::from(id), "word")?;
        std::str::from_utf8(bytes).map_err(|_| corrupt(&format!("has a word {id} that is no text")))
    }

    fn posted(&self, id: u32) -> Result<&[u8]> {
        Self::span(&self.posting_starts, &self.postings, u64::from(id), "word")
    }

    fn posted_bytes(&self, typed: &Typed) -> Result<u64> {
        let mut bytes = 0;
        for id in &typed.exact {
            if !typed.starting.contains(id) {
                bytes += self.posted(*id)?.len() as u64;
            }
        }
        let start = |id: u32| {
            read_u64_le(&self.posting_starts, id as usize * 8)
                .ok_or_else(|| corrupt(&format!("has no word {id}")))
        };
        Ok(bytes + start(typed.starting.end)?.saturating_sub(start(typed.starting.start)?))
    }

    pub(crate) fn near(&self, word: &str, most: u8, starts: bool) -> Result<Vec<u32>> {
        let builder = automaton_builder(most);
        let dfa = if starts {
            builder.build_prefix_dfa(word)
        } else {
            builder.build_dfa(word)
        };
        let first = word.chars().next().map_or(0, char::len_utf8);
        let mut after = word.as_bytes()[..first].to_vec();
        after.push(u8::MAX);
        let written = match self.word_id(word) {
            Some(id) => self.posted(id)?.len(),
            None => 0,
        };
        let mut found = Vec::new();
        let mut stream = self
            .words
            .search(Near(&dfa))
            .ge(&word.as_bytes()[..first])
            .lt(&after)
            .into_stream();
        while let Some((text, id)) = stream.next() {
            let (Distance::Exact(edits), true) = (dfa.eval(text), text != word.as_bytes()) else {
                continue;
            };
            let id = u32::try_from(id).map_err(|_| corrupt("numbers a word past a u32"))?;
            let subjects = self.posted(id)?.len();
            if subjects > written {
                found.push((edits, Reverse(subjects), id));
            }
        }
        found.sort_unstable();
        let fewest = found.first().map(|(edits, _, _)| *edits);
        Ok(found
            .into_iter()
            .take_while(|(edits, _, _)| Some(*edits) == fewest)
            .take(NEAR_WORDS)
            .map(|(_, _, id)| id)
            .collect())
    }

    pub(crate) fn importance(&self, subject: u32) -> u8 {
        self.importance
            .get(subject as usize)
            .copied()
            .unwrap_or_default()
    }

    pub(crate) fn typed(&self, word: &str, starts: bool) -> Typed {
        let mut exact = Vec::new();
        for form in std::iter::once(word.to_string()).chain(other_forms(word)) {
            exact.extend(self.word_id(&form).filter(|id| !exact.contains(id)));
        }
        Typed {
            exact,
            starting: if starts { self.starting(word) } else { 0..0 },
        }
    }

    pub(crate) fn names(&self, subject: u32, names: &mut Names) -> Result<()> {
        let mut input = Self::span(
            &self.subject_starts,
            &self.subjects,
            u64::from(subject),
            "subject",
        )?;
        names.record = get_u64(&mut input)?;
        if names.record >= self.records {
            return Err(corrupt(&format!(
                "names record {}, but the Pack has {} records",
                names.record, self.records
            )));
        }
        names.own = get_u64(&mut input)? as usize;
        names.words.clear();
        names.ends.clear();
        for _ in 0..get_u64(&mut input)? {
            for _ in 0..get_u64(&mut input)? {
                names.words.push(get_u64(&mut input)? as u32);
            }
            names.ends.push(names.words.len());
        }
        Ok(())
    }

    pub(crate) fn text(&self, words: &[u32]) -> Result<String> {
        let mut text = String::new();
        for (at, word) in words.iter().enumerate() {
            if at > 0 {
                text.push(' ');
            }
            text.push_str(self.word(*word)?);
        }
        Ok(text)
    }

    pub(crate) fn each_named(
        &self,
        typed: &[&Typed],
        mut visit: impl FnMut(u32, &Names) -> Result<bool>,
    ) -> Result<()> {
        if typed.is_empty() || typed.iter().any(|typed| typed.is_empty()) {
            return Ok(());
        }
        let mut fewest = (u64::MAX, typed[0]);
        for typed in typed {
            let bytes = self.posted_bytes(typed)?;
            if bytes < fewest.0 {
                fewest = (bytes, typed);
            }
        }
        let driver = fewest.1;
        let mut cursors = Vec::new();
        let listed = driver
            .exact
            .iter()
            .copied()
            .filter(|id| !driver.starting.contains(id))
            .chain(driver.starting.clone());
        for id in listed {
            cursors.push(Cursor {
                rest: self.posted(id)?,
                last: 0,
            });
        }
        let mut heap = BinaryHeap::with_capacity(cursors.len());
        for (at, cursor) in cursors.iter_mut().enumerate() {
            if !cursor.rest.is_empty() {
                cursor.last = get_u64(&mut cursor.rest)? as u32;
                heap.push(Reverse((cursor.last, at)));
            }
        }
        let mut names = Names::default();
        let mut before = None;
        while let Some(Reverse((subject, at))) = heap.pop() {
            let cursor = &mut cursors[at];
            if !cursor.rest.is_empty() {
                cursor.last += get_u64(&mut cursor.rest)? as u32;
                heap.push(Reverse((cursor.last, at)));
            }
            if before.replace(subject) == Some(subject) {
                continue;
            }
            self.names(subject, &mut names)?;
            if names.has_all(typed) && !visit(subject, &names)? {
                break;
            }
        }
        Ok(())
    }
}

#[derive(Default)]
struct Found {
    hits: Vec<TextSearchHit>,
    subjects: Vec<u32>,
}

struct Pass<'a> {
    shown: &'a [String],
    typed: &'a [Typed],
    floor: u8,
}

type Keep<'a> = &'a dyn Fn(&Names) -> Result<bool>;
type KeepHit<'a> = &'a dyn Fn(&TextSearchHit, &Names) -> Result<bool>;

const FAME_SCAN: usize = 1024;

impl TextSearcher {
    fn record_in_scope(&self, options: &TextAutocompleteOptions, record: RowIndex) -> Result<bool> {
        let (layer, lon, lat) = self.pack.records().point(record)?;
        let wanted = options.layer.as_deref().map(str::trim).unwrap_or_default();
        if !wanted.is_empty() && wanted != layer.as_str() {
            return Ok(false);
        }
        if options.bbox.is_some_and(|bbox| !bbox.contains(lon, lat)) {
            return Ok(false);
        }
        let mut countries = options
            .countries
            .iter()
            .map(|country| country.trim())
            .filter(|country| !country.is_empty())
            .peekable();
        if countries.peek().is_none() {
            return Ok(true);
        }
        let Some(country) = reach::country_of(&self.pack, record)? else {
            return Ok(false);
        };
        Ok(countries.any(|wanted| wanted.eq_ignore_ascii_case(country.as_str())))
    }

    fn placed_in(&self, record: RowIndex, place: &[String]) -> Result<bool> {
        let Some(context) = self.pack.boundary_context(record)? else {
            return Ok(false);
        };
        let mut words = Vec::new();
        for entry in context.admin_context.entries() {
            let name = self.pack.record_summary(entry.record_id)?.name;
            for name in
                std::iter::once(name.as_str()).chain(self.pack.language_names(entry.record_id))
            {
                words.extend(search_key(name).into_iter().flat_map(|key| {
                    key.split_whitespace()
                        .map(str::to_string)
                        .collect::<Vec<_>>()
                }));
            }
        }
        let last = place.len().saturating_sub(1);
        Ok(place.iter().enumerate().all(|(at, typed)| {
            words
                .iter()
                .any(|word| super::types_word(typed, word, at == last))
        }))
    }

    fn famed_named(
        &self,
        famed: &Famed,
        options: &TextAutocompleteOptions,
        Pass {
            shown,
            typed,
            floor,
        }: Pass<'_>,
        found: &mut Found,
        (keep, keep_hit): (Keep<'_>, KeepHit<'_>),
    ) -> Result<()> {
        let highlighter = highlight::Highlighter::new(Completion::InOrder, None, shown, true);
        let typed = typed.iter().collect::<Vec<_>>();
        let mut window = 0;
        let mut near = 0;
        let mut scanned = 0;
        famed.each_named(&typed, |subject, names| {
            let importance = famed.importance(subject);
            if importance < floor {
                return Ok(false);
            }
            if !keep(names)? || !self.record_in_scope(options, names.record)? {
                return Ok(true);
            }
            if window >= FAME_WINDOW {
                let Some([lon, lat]) = options.focus else {
                    return Ok(false);
                };
                scanned += 1;
                let (_, at_lon, at_lat) = self.pack.records().point(names.record)?;
                if !reach::reaches(importance, haversine_m(lon, lat, at_lon, at_lat)) {
                    return Ok(scanned < FAME_SCAN);
                }
                near += 1;
            } else {
                window += 1;
            }
            if !found.subjects.contains(&subject) {
                let summary = self.pack.record_summary(names.record)?;
                let mut hit = TextSearchHit::of_record(names.record, summary);
                if keep_hit(&hit, names)? {
                    hit.features.prefix = true;
                    hit.highlights = highlighter.ranges(&hit.record.label);
                    found.subjects.push(subject);
                    found.hits.push(hit);
                }
            }
            Ok(near < FAME_WINDOW && scanned < FAME_SCAN)
        })
    }

    fn famed_in_a_row(
        &self,
        famed: &Famed,
        options: &TextAutocompleteOptions,
        words: &[String],
        found: &mut Found,
        (keep, keep_hit): (Keep<'_>, KeepHit<'_>),
    ) -> Result<()> {
        let Some((last, head)) = words.split_last() else {
            return Ok(());
        };
        let Some(head) = head
            .iter()
            .map(|word| famed.word_id(word))
            .collect::<Option<Vec<_>>>()
        else {
            return Ok(());
        };
        let last = Typed {
            exact: Vec::new(),
            starting: famed.starting(last),
        };
        let typed = head
            .iter()
            .map(|id| Typed {
                exact: vec![*id],
                starting: 0..0,
            })
            .chain([last.clone()])
            .collect::<Vec<_>>();
        let in_a_row = |names: &Names| Ok(names.has_in_a_row(&head, &last) && keep(names)?);
        let pass = Pass {
            shown: words,
            typed: &typed,
            floor: 0,
        };
        self.famed_named(famed, options, pass, found, (&in_a_row, keep_hit))
    }

    pub(super) fn famed_places(
        &self,
        famed: &Famed,
        options: &TextAutocompleteOptions,
        more: bool,
    ) -> Result<Vec<TextSearchHit>> {
        let Some(text) = search_key(options.query.trim()) else {
            return Ok(Vec::new());
        };
        if typed_width(&text) < MIN_AUTOCOMPLETE_QUERY_CHARS {
            return Ok(Vec::new());
        }
        let tokens = autocomplete_query_tokens(&text);
        let mut found = Found::default();
        let any: Keep<'_> = &|_| Ok(true);
        let any_hit: KeepHit<'_> = &|_, _| Ok(true);
        self.famed_in_a_row(famed, options, &tokens, &mut found, (any, any_hit))?;
        if !more {
            return Ok(found.hits);
        }
        let own_name = |names: &Names| famed.text(names.iter().next().unwrap_or_default());
        if let [head @ .., last] = tokens.as_slice()
            && !head.is_empty()
            && last.chars().count() == 1
        {
            let starts = |names: &Names| Ok(name_starts_as(&own_name(names)?, &tokens, false));
            self.famed_in_a_row(famed, options, head, &mut found, (&starts, any_hit))?;
        }
        if tokens.len() > 1
            && !found
                .hits
                .iter()
                .any(|hit| name_starts_as(&hit.record.name, &tokens, false))
        {
            let typed = tokens
                .iter()
                .enumerate()
                .map(|(at, token)| famed.typed(token, at + 1 == tokens.len()))
                .collect::<Vec<_>>();
            let pass = Pass {
                shown: &tokens,
                typed: &typed,
                floor: 0,
            };
            self.famed_named(famed, options, pass, &mut found, (any, any_hit))?;
            for at in (1..tokens.len()).rev() {
                let (name, place) = tokens.split_at(at);
                let placed = |hit: &TextSearchHit, _: &Names| self.placed_in(hit.record_id, place);
                self.famed_in_a_row(famed, options, name, &mut found, (any, &placed))?;
            }
        }
        if let Some((rest, kinds)) = without_kind_words(&tokens) {
            let of_kind = |hit: &TextSearchHit, names: &Names| {
                if !is_of_kinds(hit, &kinds) {
                    return Ok(false);
                }
                if reach::names_in_order(&hit.record.name, &tokens) {
                    return Ok(true);
                }
                let Some(rest) = without_words_of_kind(&tokens, hit) else {
                    return Ok(false);
                };
                for name in names.iter() {
                    if famed.text(name)? == rest {
                        return Ok(true);
                    }
                }
                Ok(false)
            };
            self.famed_in_a_row(famed, options, &rest, &mut found, (any, &of_kind))?;
        }
        let long = tokens
            .iter()
            .map(|token| {
                PLACE_SHORT_FORMS
                    .iter()
                    .find(|(short, _)| short == token)
                    .map_or_else(|| token.clone(), |(_, long)| (*long).to_string())
            })
            .collect::<Vec<_>>();
        if long != tokens {
            let starts = |names: &Names| Ok(name_starts_as(&own_name(names)?, &long, false));
            self.famed_in_a_row(famed, options, &long, &mut found, (&starts, any_hit))?;
        }
        if typed_width(&text) < reach::TYPO_WIDTH {
            return Ok(found.hits);
        }
        let written = tokens.join(" ");
        let mut names = Names::default();
        let (mut typed_right, mut typed_best) = (false, 0u8);
        for subject in &found.subjects {
            famed.names(*subject, &mut names)?;
            for (at, name) in names.iter().enumerate() {
                if famed.text(name)?.starts_with(&written) {
                    typed_right |= at < names.own;
                    typed_best = typed_best.max(famed.importance(*subject));
                }
            }
        }
        if typed_right {
            return Ok(found.hits);
        }
        let mut mistyped = false;
        let mut typed = Vec::with_capacity(tokens.len());
        for (at, token) in tokens.iter().enumerate() {
            let last = at + 1 == tokens.len();
            let mut word = famed.typed(token, last);
            if let Some(most) = allowed_edits(token) {
                let mut near = famed.near(token, most, false)?;
                if near.is_empty() && last {
                    near = famed.near(token, most, true)?;
                }
                mistyped |= !near.is_empty();
                word.exact.extend(near);
            }
            typed.push(word);
        }
        if mistyped {
            let floor = typed_best.saturating_add(reach::FAME_GROUP);
            let pass = Pass {
                shown: &tokens,
                typed: &typed,
                floor,
            };
            self.famed_named(famed, options, pass, &mut found, (any, any_hit))?;
        }
        Ok(found.hits)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{container::Writer, test_support::TempDir};

    fn open(subjects: Vec<Subject>, records: u64) -> Famed {
        let dir = TempDir::new("famed");
        let scratch = Scratch::create(dir.join("scratch")).expect("scratch");
        let memory = Budget::unlimited();
        let mut sorter = ExternalSorter::new(&scratch, LABEL, &memory, usize::MAX);
        for subject in subjects {
            sorter.push(subject).expect("push");
        }
        let postings = ExternalSorter::new(&scratch, "famed-postings", &memory, usize::MAX);
        let section = write(&scratch, sorter.finish().expect("sorted"), postings).expect("section");
        let path = dir.join("pack");
        let mut pack = Writer::create(&path).expect("pack");
        pack.add_file(SECTION, VERSION, section.path())
            .expect("add");
        pack.finish().expect("finish");
        Famed::open(&Container::open(&path).expect("open"), records)
            .expect("read")
            .expect("section")
    }

    fn towns() -> Famed {
        let subject = |importance, record, own: &[&str], other: &[&str]| {
            Subject::of(importance, record, own, other).expect("named")
        };
        open(
            vec![
                subject(60, 4, &["Schiedam"], &[]),
                subject(
                    120,
                    9,
                    &["Luchthaven Schiphol", "Schiphol Airport"],
                    &["AMS"],
                ),
                subject(120, 2, &["Schiphol"], &[]),
                subject(90, 7, &["Utrecht Centraal"], &["Utrecht CS"]),
                subject(150, 1, &["Utrecht", "Utrecht", "Utrecht"], &[]),
                subject(40, 5, &["Centraal Museum"], &[]),
            ],
            10,
        )
    }

    fn records(famed: &Famed, typed: &[&Typed]) -> Vec<RowIndex> {
        let mut found = Vec::new();
        famed
            .each_named(typed, |_, names| {
                found.push(names.record);
                Ok(true)
            })
            .expect("named");
        found
    }

    fn whole(famed: &Famed, word: &str) -> Typed {
        Typed {
            exact: famed.word_id(word).into_iter().collect(),
            starting: 0..0,
        }
    }

    fn start(famed: &Famed, prefix: &str) -> Typed {
        Typed {
            exact: Vec::new(),
            starting: famed.starting(prefix),
        }
    }

    #[test]
    fn subjects_come_best_known_first_with_ties_by_record() {
        let famed = towns();
        assert_eq!(records(&famed, &[&start(&famed, "sch")]), [2, 9, 4]);
        assert_eq!(records(&famed, &[&start(&famed, "")]), [1, 2, 9, 7, 4, 5]);
        assert_eq!(
            (0..6)
                .map(|subject| famed.importance(subject))
                .collect::<Vec<_>>(),
            [150, 120, 120, 90, 60, 40]
        );
        assert!(records(&famed, &[&start(&famed, "x")]).is_empty());
        assert!(records(&famed, &[]).is_empty());
    }

    #[test]
    fn every_typed_word_must_name_the_subject() {
        let famed = towns();
        let (utrecht, c) = (whole(&famed, "utrecht"), start(&famed, "c"));
        assert_eq!(records(&famed, &[&utrecht]), [1, 7]);
        assert_eq!(records(&famed, &[&utrecht, &c]), [7]);
        assert_eq!(records(&famed, &[&c]), [7, 5]);
        assert!(records(&famed, &[&utrecht, &whole(&famed, "museum")]).is_empty());
        assert!(records(&famed, &[&utrecht, &whole(&famed, "nowhere")]).is_empty());
    }

    #[test]
    fn a_subject_keeps_its_names_in_order_once_each() {
        let famed = towns();
        let mut seen = Vec::new();
        famed
            .each_named(&[&start(&famed, "")], |_, names| {
                let texts = names
                    .iter()
                    .map(|name| famed.text(name).expect("text"))
                    .collect::<Vec<_>>();
                seen.push((names.record, names.own, texts));
                Ok(seen.len() < 3)
            })
            .expect("named");
        assert_eq!(
            seen,
            [
                (1, 1, vec!["utrecht".to_string()]),
                (2, 1, vec!["schiphol".to_string()]),
                (
                    9,
                    2,
                    vec![
                        "luchthaven schiphol".to_string(),
                        "schiphol airport".to_string(),
                        "ams".to_string()
                    ]
                ),
            ]
        );
    }

    #[test]
    fn words_in_a_row_are_told_from_words_apart() {
        let famed = towns();
        let id = |word| famed.word_id(word).expect("word");
        let mut names = Names::default();
        famed.names(3, &mut names).expect("names");
        assert_eq!(names.record, 7);
        assert!(names.has_in_a_row(&[id("utrecht")], &start(&famed, "c")));
        assert!(names.has_in_a_row(&[], &start(&famed, "cen")));
        assert!(!names.has_in_a_row(&[id("centraal")], &start(&famed, "u")));
        assert!(names.has_all(&[&start(&famed, "cs"), &whole(&famed, "centraal")]));
    }

    #[test]
    fn a_mistyped_word_finds_the_nearest_better_known_words() {
        let famed = towns();
        let word = |id| famed.word(id).expect("word").to_string();
        let near = |typed, most, starts| {
            famed
                .near(typed, most, starts)
                .expect("near")
                .into_iter()
                .map(word)
                .collect::<Vec<_>>()
        };
        assert_eq!(near("utrect", 1, false), ["utrecht"]);
        assert_eq!(near("schipol", 1, false), ["schiphol"]);
        assert!(
            near("atrecht", 1, false).is_empty(),
            "the first letter is kept"
        );
        assert!(
            near("schiphol", 1, false).is_empty(),
            "the word itself is not near"
        );
        assert_eq!(near("schipo", 1, true), ["schiphol"]);
        assert!(near("schipo", 1, false).is_empty());
    }

    #[test]
    fn a_damaged_section_is_refused_with_what_is_wrong() {
        let read = |bytes: &[u8]| {
            let dir = TempDir::new("famed-damaged");
            let path = dir.join("pack");
            let mut pack = Writer::create(&path).expect("pack");
            pack.add(SECTION, VERSION, bytes).expect("add");
            pack.finish().expect("finish");
            Famed::open(&Container::open(&path).expect("open"), 3)
                .expect_err("refused")
                .to_string()
        };
        assert_eq!(
            read(&[1, 2]),
            "Pack is inconsistent: places/famed is 2 bytes, too few to hold its sizes"
        );
        let mut sizes = [0u8; 64];
        sizes[0] = 9;
        assert_eq!(
            read(&sizes),
            "Pack is inconsistent: places/famed says part 0 takes 9 bytes, more than its 64 \
             bytes can hold"
        );
        let mut padded = [0u8; 65].to_vec();
        padded[0] = 0;
        assert_eq!(
            read(&padded),
            "Pack is inconsistent: places/famed has 1 bytes after its last part"
        );
        assert!(
            read(&[0u8; 64])
                .starts_with("Pack is inconsistent: places/famed has unreadable words, ")
        );
    }

    #[test]
    fn a_subject_naming_a_record_past_the_pack_is_refused() {
        let famed = open(
            vec![Subject::of(60, 4, &["Schiedam"], &[]).expect("named")],
            4,
        );
        let refused = famed
            .each_named(&[&start(&famed, "s")], |_, _| Ok(true))
            .expect_err("refused");
        assert_eq!(
            refused.to_string(),
            "Pack is inconsistent: places/famed names record 4, but the Pack has 4 records"
        );
    }
}
