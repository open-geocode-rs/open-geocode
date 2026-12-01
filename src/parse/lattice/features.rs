use super::{
    CountryCode, MAX_SPAN_TOKENS, Tokens,
    decode::Span,
    dictionary::{Dictionaries, Field, Match, level},
};

const BLOCKS: &[(&str, &[&str])] = &[
    ("bias", &["bias"]),
    ("span_tokens", &["1", "2", "3", "4", "5"]),
    (
        "position",
        &[
            "first",
            "last",
            "break_before",
            "break_after",
            "whole_query",
            "break_inside",
        ],
    ),
    (
        "neighbour",
        &[
            "prev_unit_word",
            "prev_number",
            "prev_street_type",
            "prev_alpha",
            "next_street_type",
            "next_number",
            "next_unit_word",
            "next_alpha",
        ],
    ),
    (
        "shape",
        &[
            "digits",
            "digits_letter",
            "letters_digits",
            "alpha",
            "mixed",
        ],
    ),
    (
        "script",
        &["latin", "greek", "cyrillic", "semitic", "cjk", "other"],
    ),
    ("length", &["1", "2", "3", "4-5", "6-8", "9+"]),
    ("digits", &["1-2", "3", "4", "5", "6+"]),
    (
        "number_position",
        &["first", "last", "after_unit_word", "before_number"],
    ),
    (
        "vocabulary",
        &[
            "street_type",
            "unit_word",
            "street_type_suffix",
            "unknown_word",
            "unspaced",
        ],
    ),
    ("dict_distance", &FIELD_BY_DISTANCE),
    ("dict_tokens", &FIELD_BY_TOKENS),
    ("dict_frequency", &FIELD_BY_FREQUENCY),
    ("dict_short", &FIELD_BY_SHORT),
    ("dict_in_country", &DICT_FIELDS),
    ("joined", &["number_parts", "hyphen_before", "hyphen_after"]),
    ("postcode_any", &["1", "2", "3"]),
    ("postcode_country", &["1", "2", "3"]),
    ("dict_cover", &DICT_COVER),
    ("phrase", &PHRASE_KINDS),
    ("phrase_before", &PHRASE_KINDS),
    ("phrase_after", &PHRASE_KINDS),
    ("chain", &["2", "3", "4+", "with_region"]),
    (
        "dict_level",
        &["district", "locality", "neighbourhood", "place"],
    ),
    ("glued_phrase", &["unit", "po_box", "level", "admin_type"]),
    ("dict_dominant", &DICT_FIELDS),
    ("street_alias", &["bare", "tail"]),
    (
        "grounding",
        &["no_locality", "no_region", "no_country", "no_postcode"],
    ),
    ("field", &["address_line"]),
    ("dict_share", &FIELD_BY_SHARE),
    ("dict_prefix", &DICT_FIELDS),
];

const PHRASE_KINDS: [&str; 8] = [
    "unit",
    "po_box",
    "level",
    "building",
    "street_type",
    "directional",
    "near",
    "category",
];

const DICT_COVER: [&str; 10] = [
    "locality:begin",
    "locality:inside",
    "region:begin",
    "region:inside",
    "street:begin",
    "street:inside",
    "country:begin",
    "country:inside",
    "poi:begin",
    "poi:inside",
];

const FIELD_BY_SHARE: [&str; 20] = [
    "locality:under_10",
    "locality:under_50",
    "locality:under_90",
    "locality:most",
    "region:under_10",
    "region:under_50",
    "region:under_90",
    "region:most",
    "street:under_10",
    "street:under_50",
    "street:under_90",
    "street:most",
    "country:under_10",
    "country:under_50",
    "country:under_90",
    "country:most",
    "poi:under_10",
    "poi:under_50",
    "poi:under_90",
    "poi:most",
];
const DICT_FIELDS: [&str; 5] = ["locality", "region", "street", "country", "poi"];
const FIELD_BY_DISTANCE: [&str; 15] = [
    "locality:0",
    "locality:1",
    "locality:2",
    "region:0",
    "region:1",
    "region:2",
    "street:0",
    "street:1",
    "street:2",
    "country:0",
    "country:1",
    "country:2",
    "poi:0",
    "poi:1",
    "poi:2",
];
const FIELD_BY_TOKENS: [&str; 25] = [
    "locality:1",
    "locality:2",
    "locality:3",
    "locality:4",
    "locality:5",
    "region:1",
    "region:2",
    "region:3",
    "region:4",
    "region:5",
    "street:1",
    "street:2",
    "street:3",
    "street:4",
    "street:5",
    "country:1",
    "country:2",
    "country:3",
    "country:4",
    "country:5",
    "poi:1",
    "poi:2",
    "poi:3",
    "poi:4",
    "poi:5",
];
const FIELD_BY_FREQUENCY: [&str; 30] = [
    "locality:1",
    "locality:2-9",
    "locality:10-99",
    "locality:100-999",
    "locality:1000-9999",
    "locality:10000+",
    "region:1",
    "region:2-9",
    "region:10-99",
    "region:100-999",
    "region:1000-9999",
    "region:10000+",
    "street:1",
    "street:2-9",
    "street:10-99",
    "street:100-999",
    "street:1000-9999",
    "street:10000+",
    "country:1",
    "country:2-9",
    "country:10-99",
    "country:100-999",
    "country:1000-9999",
    "country:10000+",
    "poi:1",
    "poi:2-9",
    "poi:10-99",
    "poi:100-999",
    "poi:1000-9999",
    "poi:10000+",
];
const FIELD_BY_SHORT: [&str; 10] = [
    "locality:1-2",
    "locality:3",
    "region:1-2",
    "region:3",
    "street:1-2",
    "street:3",
    "country:1-2",
    "country:3",
    "poi:1-2",
    "poi:3",
];

#[derive(Debug, Clone, Copy)]
#[repr(usize)]
enum Block {
    Bias,
    SpanTokens,
    Position,
    Neighbour,
    Shape,
    Script,
    Length,
    Digits,
    NumberPosition,
    Vocabulary,
    DictDistance,
    DictTokens,
    DictFrequency,
    DictShort,
    DictInCountry,
    Joined,
    PostcodeAny,
    PostcodeCountry,
    DictCover,
    Phrase,
    PhraseBefore,
    PhraseAfter,
    Chain,
    DictLevel,
    GluedPhrase,
    DictDominant,
    StreetAlias,
    Grounding,
    Field,
    DictShare,
    DictPrefix,
}

const fn offset(block: Block) -> u32 {
    let mut offset = 0;
    let mut index = 0;
    while index < block as usize {
        offset += BLOCKS[index].1.len();
        index += 1;
    }
    offset as u32
}

const NAMED: usize = offset(Block::DictPrefix) as usize + 5;
const NAMED_BEFORE_FIELD: usize = offset(Block::Field) as usize;
const AFFIX_SIZES: [usize; 3] = [2, 3, 4];
pub(super) const AFFIX_BUCKETS: usize = 1_024;
const AFFIX_BLOCKS: usize = 2 * AFFIX_SIZES.len();
const WORDS: usize = NAMED + AFFIX_BLOCKS * AFFIX_BUCKETS;
pub(super) const WORD_BUCKETS: usize = 1 << 15;
pub(super) const COUNT: usize = WORDS + WORD_BUCKETS;

pub(super) fn cover(field: Field, begins: bool) -> Option<u32> {
    let index = field_index(field)?;
    Some(id(Block::DictCover, index * 2 + usize::from(!begins)))
}

pub(super) const fn cover_base() -> u32 {
    offset(Block::DictCover)
}

pub(super) fn chain_feature(chain: super::Chain) -> u32 {
    id(Block::Chain, chain.pieces.clamp(2, 4) - 2)
}

pub(super) fn chain_region() -> u32 {
    id(Block::Chain, 3)
}

pub(super) fn is_exact_region_in(span: &Span, country: CountryCode) -> bool {
    let region = field_index(Field::Region).expect("region field");
    span.features.contains(&id(Block::DictDistance, region * 3))
        && span
            .country_features
            .contains(&(country, id(Block::DictInCountry, region)))
}

pub(super) fn is_postcode_country(feature: u32) -> bool {
    let start = offset(Block::PostcodeCountry);
    (start..start + 3).contains(&feature)
}

pub(super) fn ground(span: &mut Span) {
    let distance = |field: Field| {
        let index = field_index(field).expect("a name field") as u32;
        let first = offset(Block::DictDistance) + 3 * index;
        first..first + 3
    };
    let chains = offset(Block::Chain)..offset(Block::Chain) + 3;
    let postcodes = offset(Block::PostcodeAny)..offset(Block::PostcodeAny) + 3;
    let has =
        |range: std::ops::Range<u32>| span.features.iter().any(|feature| range.contains(feature));
    let explained = [
        has(distance(Field::Locality)) || has(chains),
        has(distance(Field::Region)),
        has(distance(Field::Country)),
        has(postcodes),
    ];
    for (index, explained) in explained.into_iter().enumerate() {
        if !explained {
            span.features.push(id(Block::Grounding, index));
        }
    }
}

fn field_index(field: Field) -> Option<usize> {
    match field {
        Field::Locality => Some(0),
        Field::Region => Some(1),
        Field::Street => Some(2),
        Field::Country => Some(3),
        Field::Poi => Some(4),
        _ => None,
    }
}

fn id(block: Block, index: usize) -> u32 {
    debug_assert!(index < BLOCKS[block as usize].1.len());
    offset(block) + index as u32
}

pub(super) fn name(id: u32) -> String {
    if let Some(bucket) = (id as usize).checked_sub(WORDS) {
        return if bucket < WORD_BUCKETS {
            format!("word:{bucket}")
        } else {
            format!("unknown:{id}")
        };
    }
    if let Some(affix) = (id as usize).checked_sub(NAMED) {
        let (block, bucket) = (affix / AFFIX_BUCKETS, affix % AFFIX_BUCKETS);
        if block < AFFIX_BLOCKS {
            let side = if block < AFFIX_SIZES.len() {
                "prefix"
            } else {
                "suffix"
            };
            let size = AFFIX_SIZES[block % AFFIX_SIZES.len()];
            return format!("affix:{side}{size}:{bucket}");
        }
        return format!("unknown:{id}");
    }
    let mut first = 0;
    for (block, names) in BLOCKS {
        let index = id as usize - first;
        if index < names.len() {
            return format!("{block}:{}", names[index]);
        }
        first += names.len();
    }
    format!("unknown:{id}")
}

pub(super) fn address_line() -> u32 {
    id(Block::Field, 0)
}

pub(super) fn schema_before_field() -> (u64, usize, usize) {
    let names = (0..COUNT as u32)
        .filter(|id| !(NAMED_BEFORE_FIELD..NAMED).contains(&(*id as usize)))
        .map(name)
        .collect::<Vec<_>>()
        .join("\n");
    (
        xxhash_rust::xxh3::xxh3_64(names.as_bytes()),
        NAMED_BEFORE_FIELD,
        NAMED - NAMED_BEFORE_FIELD,
    )
}

pub(super) fn schema() -> u64 {
    let names = (0..COUNT as u32).map(name).collect::<Vec<_>>().join("\n");
    xxhash_rust::xxh3::xxh3_64(names.as_bytes())
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Shape {
    Digits,
    DigitsLetter,
    LettersDigits,
    Alpha,
    Mixed,
}

#[derive(Debug, Clone)]
pub(super) struct TokenInfo {
    pub shape: Shape,
    pub script: Option<usize>,
    pub chars: usize,
    pub has_digit: bool,
    pub street_type: bool,
    pub unit_word: bool,
    pub street_type_suffix: bool,
    pub known_word: bool,
    pub unspaced: bool,
}

impl TokenInfo {
    pub(super) fn new(word: &str, dictionaries: &Dictionaries) -> Self {
        let chars = word.chars().count();
        let digits = word
            .chars()
            .filter(|character| super::is_numeral(*character))
            .count();
        let leading_digits = word
            .chars()
            .take_while(|character| super::is_numeral(*character))
            .count();
        let leading_letters = word
            .chars()
            .take_while(|character| character.is_alphabetic() && !super::is_numeral(*character))
            .count();
        let shape = if digits == chars {
            Shape::Digits
        } else if digits == 0 {
            Shape::Alpha
        } else if leading_digits == digits && leading_digits + 1 == chars {
            Shape::DigitsLetter
        } else if leading_letters > 0 && leading_letters + digits == chars {
            Shape::LettersDigits
        } else {
            Shape::Mixed
        };
        Self {
            shape,
            script: word
                .chars()
                .find(|character| character.is_alphabetic())
                .map(script),
            chars,
            has_digit: digits > 0,
            street_type: dictionaries.contains(Field::StreetType, word),
            unit_word: dictionaries.contains(Field::Unit, word),
            street_type_suffix: shape == Shape::Alpha && has_street_type_suffix(word, dictionaries),
            known_word: dictionaries.contains(Field::Word, word)
                || dictionaries.contains(Field::StreetType, word)
                || dictionaries.contains(Field::Unit, word),
            unspaced: word.chars().any(super::is_unspaced),
        }
    }

    pub(super) fn is_number(&self) -> bool {
        matches!(self.shape, Shape::Digits | Shape::DigitsLetter)
    }

    fn is_alpha(&self) -> bool {
        self.shape == Shape::Alpha
    }
}

fn has_street_type_suffix(word: &str, dictionaries: &Dictionaries) -> bool {
    let boundaries = word
        .char_indices()
        .map(|(index, _)| index)
        .collect::<Vec<_>>();
    let chars = boundaries.len();
    (3..chars.saturating_sub(2))
        .any(|start| dictionaries.contains(Field::StreetType, &word[boundaries[start]..]))
}

fn script(character: char) -> usize {
    use unicode_script::{Script, UnicodeScript};
    if character.is_ascii_alphabetic() {
        return 0;
    }
    match character.script() {
        Script::Latin => 0,
        Script::Greek => 1,
        Script::Cyrillic => 2,
        Script::Hebrew | Script::Arabic | Script::Syriac => 3,
        Script::Han | Script::Hiragana | Script::Katakana | Script::Hangul => 4,
        _ => 5,
    }
}

fn frequency_bucket(count: u64) -> usize {
    match count {
        0..=1 => 0,
        2..=9 => 1,
        10..=99 => 2,
        100..=999 => 3,
        1_000..=9_999 => 4,
        _ => 5,
    }
}

pub(super) struct FeatureSet {
    start: usize,
    end: usize,
    features: Vec<u32>,
    country_features: Vec<(CountryCode, u32)>,
}

impl FeatureSet {
    pub(super) fn new(tokens: &Tokens, infos: &[TokenInfo], start: usize, end: usize) -> Self {
        let mut set = Self {
            start,
            end,
            features: Vec::with_capacity(24),
            country_features: Vec::new(),
        };
        let len = tokens.len();
        set.push(Block::Bias, 0);
        for word in &tokens.words[start..end] {
            let bucket = xxhash_rust::xxh3::xxh3_64(word.as_bytes()) % WORD_BUCKETS as u64;
            set.features.push((WORDS + bucket as usize) as u32);
        }
        set.push(Block::SpanTokens, set.length_bucket());
        let position = [
            start == 0,
            end == len,
            tokens.breaks[start],
            end < len && tokens.breaks[end],
            start == 0 && end == len,
            (start + 1..end).any(|index| tokens.breaks[index]),
        ];
        set.flags(Block::Position, &position);
        let prev = start.checked_sub(1).map(|index| &infos[index]);
        let next = infos.get(end);
        let neighbour = [
            prev.is_some_and(|info| info.unit_word),
            prev.is_some_and(TokenInfo::is_number),
            prev.is_some_and(|info| info.street_type),
            prev.is_some_and(TokenInfo::is_alpha),
            next.is_some_and(|info| info.street_type),
            next.is_some_and(TokenInfo::is_number),
            next.is_some_and(|info| info.unit_word),
            next.is_some_and(TokenInfo::is_alpha),
        ];
        set.flags(Block::Neighbour, &neighbour);
        if end - start == 1 {
            set.token(&infos[start], position, neighbour);
            let hyphen = |index: usize| tokens.joiners.get(index) == Some(&Some('-'));
            set.flags(Block::Joined, &[false, hyphen(start), hyphen(end)]);
        }
        set
    }

    fn token(&mut self, info: &TokenInfo, position: [bool; 6], neighbour: [bool; 8]) {
        self.push(Block::Shape, info.shape as usize);
        if let Some(script) = info.script {
            self.push(Block::Script, script);
        }
        let length = match info.chars {
            0..=1 => 0,
            2 => 1,
            3 => 2,
            4..=5 => 3,
            6..=8 => 4,
            _ => 5,
        };
        self.push(Block::Length, length);
        if info.shape == Shape::Digits {
            let digits = match info.chars {
                0..=2 => 0,
                3 => 1,
                4 => 2,
                5 => 3,
                _ => 4,
            };
            self.push(Block::Digits, digits);
        }
        if info.is_number() {
            self.flags(
                Block::NumberPosition,
                &[position[0], position[1], neighbour[0], neighbour[5]],
            );
        }
        self.flags(
            Block::Vocabulary,
            &[
                info.street_type,
                info.unit_word,
                info.street_type_suffix,
                !info.known_word && info.shape == Shape::Alpha,
                info.unspaced,
            ],
        );
    }

    pub(super) fn dictionary_hit(&mut self, field: Field, hit: &Match, key_chars: usize) {
        let Some(field_index) = field_index(field) else {
            return;
        };
        self.push(
            Block::DictDistance,
            field_index * 3 + usize::from(hit.distance.min(2)),
        );
        self.push(Block::DictTokens, field_index * 5 + self.length_bucket());
        self.push(
            Block::DictFrequency,
            field_index * 6 + frequency_bucket(hit.entry.count),
        );
        match key_chars {
            0..=2 => self.push(Block::DictShort, field_index * 2),
            3 => self.push(Block::DictShort, field_index * 2 + 1),
            _ => {}
        }
        if let Some(country) = hit.entry.country {
            self.country_features
                .push((country, id(Block::DictInCountry, field_index)));
        }
        if field == Field::Locality {
            for (index, bit) in [
                level::DISTRICT,
                level::LOCALITY,
                level::NEIGHBOURHOOD,
                level::PLACE,
            ]
            .into_iter()
            .enumerate()
            {
                if hit.entry.levels & bit != 0 {
                    self.push(Block::DictLevel, index);
                }
            }
        }
    }

    pub(super) fn dictionary_share(&mut self, field: Field, count: u64, total: u64) {
        let Some(field_index) = field_index(field) else {
            return;
        };
        let bucket = match count * 100 / total.max(1) {
            0..10 => 0,
            10..50 => 1,
            50..90 => 2,
            _ => 3,
        };
        self.push(Block::DictShare, field_index * 4 + bucket);
    }

    pub(super) fn dictionary_prefix(&mut self, field: Field) {
        if let Some(field_index) = field_index(field) {
            self.push(Block::DictPrefix, field_index);
        }
    }

    pub(super) fn affixes(&mut self, word: &str) {
        let bounds = word
            .char_indices()
            .map(|(index, _)| index)
            .chain(std::iter::once(word.len()))
            .collect::<Vec<_>>();
        let chars = bounds.len() - 1;
        for (index, size) in AFFIX_SIZES.into_iter().enumerate() {
            if chars <= size {
                break;
            }
            let prefix = &word[..bounds[size]];
            let suffix = &word[bounds[chars - size]..];
            for (side, affix) in [(0, prefix), (1, suffix)] {
                let block = side * AFFIX_SIZES.len() + index;
                let bucket = xxhash_rust::xxh3::xxh3_64_with_seed(affix.as_bytes(), block as u64)
                    % AFFIX_BUCKETS as u64;
                self.features
                    .push((NAMED + block * AFFIX_BUCKETS + bucket as usize) as u32);
            }
        }
    }

    pub(super) fn phrase(&mut self, kinds: u8) {
        self.phrase_bits(Block::Phrase, kinds);
    }

    pub(super) fn phrase_neighbours(&mut self, before: u8, after: u8) {
        self.phrase_bits(Block::PhraseBefore, before);
        self.phrase_bits(Block::PhraseAfter, after);
    }

    fn phrase_bits(&mut self, block: Block, kinds: u8) {
        for kind in (0..PHRASE_KINDS.len()).filter(|kind| kinds & (1 << kind) != 0) {
            self.push(block, kind);
        }
    }

    pub(super) fn chain(&mut self, pieces: usize, region: bool) {
        self.features
            .push(chain_feature(super::Chain { pieces, region }));
        if region {
            self.features.push(chain_region());
        }
    }

    pub(super) fn range(&self) -> (usize, usize) {
        (self.start, self.end)
    }

    pub(super) fn glued_phrase(&mut self, glued: super::Glued) {
        let index = match glued {
            super::Glued::Unit => 0,
            super::Glued::PoBox => 1,
            super::Glued::Level => 2,
            super::Glued::AdminType => 3,
        };
        self.push(Block::GluedPhrase, index);
    }

    pub(super) fn dominant_field(&mut self, field: Field) {
        if let Some(index) = field_index(field) {
            self.push(Block::DictDominant, index);
        }
    }

    pub(super) fn street_alias(&mut self, tail: bool) {
        self.push(Block::StreetAlias, usize::from(tail));
    }

    pub(super) fn number_in_parts(&mut self) {
        self.push(Block::Joined, 0);
    }

    pub(super) fn postcode_any(&mut self) {
        self.push(Block::PostcodeAny, self.end - self.start - 1);
    }

    pub(super) fn postcode_in(&mut self, country: CountryCode) {
        self.country_features.push((
            country,
            id(Block::PostcodeCountry, self.end - self.start - 1),
        ));
    }

    fn length_bucket(&self) -> usize {
        (self.end - self.start).min(MAX_SPAN_TOKENS) - 1
    }

    pub(super) fn into_span(self) -> Span {
        Span {
            start: self.start,
            end: self.end,
            features: self.features,
            country_features: self.country_features,
        }
    }

    fn push(&mut self, block: Block, index: usize) {
        self.features.push(id(block, index));
    }

    fn flags(&mut self, block: Block, flags: &[bool]) {
        for (index, flag) in flags.iter().enumerate() {
            if *flag {
                self.push(block, index);
            }
        }
    }
}

pub(super) fn by_name(name: &str) -> u32 {
    (0..NAMED as u32)
        .find(|id| self::name(*id) == name)
        .unwrap_or_else(|| panic!("no feature {name}"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_feature_has_a_unique_name() {
        let names = (0..COUNT as u32).map(name).collect::<Vec<_>>();
        let unique = names.iter().collect::<std::collections::HashSet<_>>();
        assert_eq!(unique.len(), COUNT);
        for id in 0..NAMED as u32 {
            assert_eq!(by_name(&name(id)), id, "{}", name(id));
        }
    }

    #[test]
    fn affixes_hash_the_starts_and_ends_shorter_than_the_word() {
        let features = |word: &str| {
            let tokens = Tokens::from_words(&[word]);
            let infos = [TokenInfo::new(word, &Dictionaries::empty())];
            let mut set = FeatureSet::new(&tokens, &infos, 0, 1);
            let before = set.features.len();
            set.affixes(word);
            set.features[before..]
                .iter()
                .map(|id| name(*id))
                .collect::<Vec<_>>()
        };
        let names = features("bahnhofstrasse");
        assert_eq!(names.len(), 6);
        for (index, block) in [
            "prefix2", "suffix2", "prefix3", "suffix3", "prefix4", "suffix4",
        ]
        .into_iter()
        .enumerate()
        {
            assert!(
                names[index].starts_with(&format!("affix:{block}:")),
                "{names:?}"
            );
        }
        assert_eq!(features("hauptstrasse")[5], names[5]);
        assert_eq!(features("abc").len(), 2, "only affixes shorter than it");
        assert!(features("ab").is_empty());
        assert_eq!(features("みなとみらい").len(), 6);
    }

    #[test]
    fn shapes_tell_numbers_from_units_and_words() {
        let dictionaries = Dictionaries::empty();
        let shape = |word| TokenInfo::new(word, &dictionaries).shape;
        assert_eq!(shape("670"), Shape::Digits);
        assert_eq!(shape("221b"), Shape::DigitsLetter);
        assert_eq!(shape("fl36"), Shape::LettersDigits);
        assert_eq!(shape("king"), Shape::Alpha);
        assert_eq!(shape("münchen"), Shape::Alpha);
        assert_eq!(shape("m5v"), Shape::Mixed);
        assert_eq!(shape("1st"), Shape::Mixed);
        assert_eq!(TokenInfo::new("улица", &dictionaries).script, Some(2));
        assert_eq!(shape("１２"), Shape::Digits);
        assert_eq!(shape("八"), Shape::Digits);
        assert_eq!(shape("٣"), Shape::Digits);
        assert_eq!(shape("丁"), Shape::Alpha);
    }
}
