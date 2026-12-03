use std::sync::LazyLock;

use regex::Regex;

use crate::{api::PartMatch, pack::PointPrecision, record::Layer, util::fold::search_key};

use super::{TextSearchHit, numbered_area};

const MARKERS: &str = include_str!("../parse/lattice/data/house_number_markers.txt");
const PLACE_MARKERS: &str = include_str!("../parse/lattice/data/glue_markers.txt");
const SUBDIVISIONS: &str = include_str!("../parse/lattice/data/area_subdivision_markers.txt");
const DIGITS: &str = "[0-9０-９]{1,8}";
const DASH: &str = "[-‐‑–－]";

fn markers() -> impl Iterator<Item = (&'static str, &'static str)> {
    MARKERS.lines().map(|row| {
        row.split_once('\t')
            .expect("a marker row holds a position and a marker")
    })
}

static QUERY_NUMBER: LazyLock<Regex> = LazyLock::new(|| {
    let pattern = |role| {
        markers()
            .filter(|(position, _)| *position == role || *position == "both")
            .map(|(_, marker)| regex::escape(marker))
            .collect::<Vec<_>>()
            .join("|")
    };
    let separators = pattern("separator");
    let endings = pattern("terminal");
    Regex::new(&format!(
        r"{DIGITS}(?:\s*(?:{separators}|{DASH})\s*{DIGITS}){{0,3}}(?:\s*(?:{endings}))?\z"
    ))
    .expect("valid number marker lexicon")
});
static STORED_NUMBER: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(&format!(r"\A{DIGITS}(?:{DASH}{DIGITS}){{0,3}}\z"))
        .expect("valid stored number pattern")
});

#[derive(Clone)]
pub(super) struct AddressVariant {
    pub(super) query: String,
    number: String,
    prefix: String,
    unit: Option<String>,
    french: bool,
    witnessed: Option<WrittenAddress>,
    ambiguous: bool,
    pub(super) partial: bool,
    pub(super) streets: Vec<String>,
}

impl AddressVariant {
    fn new(prefix: &str, number: String) -> Self {
        Self {
            query: format!("{prefix}{}", number.replace(' ', "-")),
            number,
            prefix: prefix.to_owned(),
            unit: None,
            french: false,
            witnessed: None,
            ambiguous: false,
            partial: false,
            streets: Vec::new(),
        }
    }

    pub(super) fn unique_confirmed(&self, hits: Vec<TextSearchHit>) -> Option<TextSearchHit> {
        if self.ambiguous {
            return None;
        }
        let mut confirmed = hits.into_iter().filter(|hit| self.confirms(hit));
        let mut first = confirmed.next()?;
        let mut addresses = self.witnessed.iter().cloned().collect::<Vec<_>>();
        for address in std::iter::once(written_address(&first))
            .chain(confirmed.map(|hit| written_address(&hit)))
        {
            if addresses.iter().any(|seen| !seen.same(&address)) {
                return None;
            }
            addresses.push(address);
        }
        first.confidence = None;
        let matched = &mut first.matched;
        matched.housenumber.get_or_insert(PartMatch::Matched);
        matched.street.get_or_insert(PartMatch::Matched);
        matched.locality.get_or_insert(PartMatch::Matched);
        if self.partial {
            first.matched.housenumber = Some(PartMatch::Partial);
        }
        if self.unit.is_some() {
            first.matched.unit = Some(PartMatch::Matched);
        }
        Some(first)
    }

    pub(super) fn holds_written(&self, hits: &[TextSearchHit]) -> bool {
        !self.partial && (self.ambiguous || hits.iter().any(|hit| self.confirms(hit)))
    }

    pub(super) fn area_text(&self) -> &str {
        self.prefix.trim_end()
    }

    pub(super) fn names_last(&self, hit: &TextSearchHit) -> bool {
        written_street(&self.prefix, &hit.record.name)
    }

    pub(super) fn on_written_street(&self, hit: &TextSearchHit) -> bool {
        hit.record.layer == Layer::Address.as_str()
            && hit
                .record
                .address
                .street
                .as_deref()
                .is_some_and(|street| written_street(&self.prefix, street))
            && self.writes_town(hit)
    }

    pub(super) fn number(&self) -> &str {
        &self.number
    }

    pub(super) fn matches_number(&self, stored: &str) -> bool {
        same_number(stored, &self.number)
    }

    pub(super) fn unit_match(&self, stored: Option<&str>) -> Option<PartMatch> {
        let sought = self.unit.as_deref().and_then(search_key)?;
        Some(match stored.and_then(search_key) {
            Some(stated) if super::names_unit(&stated, &sought) => PartMatch::Matched,
            _ => PartMatch::Unmatched,
        })
    }

    fn written_number(&self) -> String {
        let mut number = self.number.replace(' ', "-");
        if let Some(unit) = &self.unit {
            number.push_str(" #");
            number.push_str(unit);
        }
        number
    }

    pub(super) fn written_lead(&self) -> Option<u64> {
        lead(&self.number)
    }

    pub(super) fn number_distance(&self, stored: &str) -> (u64, u64) {
        let groups = |number: &str| {
            search_key(number)
                .unwrap_or_default()
                .split(' ')
                .map(|group| group.parse::<u64>().unwrap_or(u64::MAX / 2))
                .collect::<Vec<_>>()
        };
        let (written, stored) = (groups(&self.number), groups(stored));
        let at = |groups: &[u64], index: usize| groups.get(index).copied().unwrap_or(0);
        (
            at(&written, 0).abs_diff(at(&stored, 0)),
            at(&written, 1).abs_diff(at(&stored, 1)),
        )
    }

    pub(super) fn on_street(&self, hits: &[TextSearchHit]) -> Option<TextSearchHit> {
        let block = self.number.split(' ').next()?;
        let on_street = hits.iter().filter(|hit| {
            hit.record.layer == Layer::Address.as_str()
                && !hit.fallback
                && hit.record.point.is_some_and(|point| {
                    matches!(
                        point.precision,
                        PointPrecision::Point | PointPrecision::Centroid
                    )
                })
                && hit
                    .record
                    .address
                    .street
                    .as_deref()
                    .is_some_and(|street| written_street(&self.prefix, street))
                && self.writes_town(hit)
        });
        let in_block = |hit: &&TextSearchHit| {
            hit.record
                .address
                .housenumber
                .as_deref()
                .and_then(search_key)
                .is_some_and(|number| number.split(' ').next() == Some(block))
        };
        let mut hit = on_street
            .clone()
            .find(in_block)
            .or_else(|| on_street.clone().next())?
            .clone();
        hit.confidence = None;
        hit.matched.housenumber = Some(if in_block(&&hit) {
            PartMatch::Partial
        } else {
            PartMatch::Unmatched
        });
        if let Some(unit) = self.unit_match(hit.record.address.unit.as_deref()) {
            hit.matched.unit = Some(unit);
        }
        Some(hit)
    }

    pub(super) fn into_stored(self, stored: impl Fn(&str) -> u64) -> Vec<Self> {
        if !self.prefix.chars().any(crate::parse::lattice::is_unspaced) {
            return vec![self];
        }
        let keys = area_ends(&self.prefix)
            .into_iter()
            .filter_map(|prefix| search_key(prefix).map(|key| key.replace(' ', "")))
            .collect::<Vec<_>>();
        for (index, key) in keys.iter().enumerate() {
            if let Some(found) = self.stored_at(key, index > 0, &stored) {
                return found;
            }
        }
        Vec::new()
    }

    fn stored_at(
        &self,
        key: &str,
        rewrite: bool,
        stored: &impl Fn(&str) -> u64,
    ) -> Option<Vec<Self>> {
        for (at, _) in key.char_indices() {
            let end = &key[at..];
            if end.chars().count() < 2 {
                break;
            }
            let forms = [end.to_owned(), format!("字{end}"), format!("大字{end}")]
                .into_iter()
                .map(|text| (stored(&text), text))
                .filter(|(count, _)| *count > 0)
                .collect::<Vec<_>>();
            let held = forms
                .iter()
                .map(|(_, text)| text.clone())
                .collect::<Vec<_>>();
            let written = forms.into_iter().max_by_key(|(count, _)| *count);
            let mut spellings = numbered_area::respellings(end)
                .into_iter()
                .map(|spelling| (stored(&spelling), spelling, true))
                .filter(|(count, _, _)| *count > 0)
                .chain(written.map(|(count, text)| (count, text, false)))
                .collect::<Vec<_>>();
            if spellings.is_empty() {
                continue;
            }
            spellings.sort_by_key(|(count, _, _)| std::cmp::Reverse(*count));
            let mut all = held;
            all.extend(
                spellings
                    .iter()
                    .filter(|(_, _, respelt)| *respelt)
                    .map(|(_, spelling, _)| spelling.clone()),
            );
            return Some(
                spellings
                    .into_iter()
                    .map(|(_, spelling, respelt)| Self {
                        query: if respelt || rewrite {
                            format!("{}{spelling}{}", &key[..at], self.written_number())
                        } else {
                            self.query.clone()
                        },
                        streets: all.clone(),
                        ..self.clone()
                    })
                    .collect(),
            );
        }
        None
    }

    pub(super) fn could_add_witness(&self, hit: &TextSearchHit) -> bool {
        !self.ambiguous
            && !self
                .witnessed
                .as_ref()
                .is_some_and(|seen| seen.same(&written_address(hit)))
            && self.matches_written(hit)
    }

    pub(super) fn add_witness(&mut self, hit: &TextSearchHit) {
        if self.confirms(hit) {
            self.ambiguous = self.witnessed.replace(written_address(hit)).is_some();
        }
    }

    fn confirms(&self, hit: &TextSearchHit) -> bool {
        self.matches_written(hit)
            && (self.reads_right(hit)
                || (!self.french
                    && hit.features.country == crate::parse::lattice::CountryCode::parse("JP")
                    && self.writes_town(hit)))
    }

    fn writes_town(&self, hit: &TextSearchHit) -> bool {
        let address = &hit.record.address;
        let (Some(street), Some(town)) = (
            address.street.as_deref().and_then(compact),
            address.locality.as_deref().and_then(compact),
        ) else {
            return false;
        };
        let Some(before) = area_ends(&self.prefix).into_iter().find_map(|prefix| {
            compact(prefix)?
                .strip_suffix(street.as_str())
                .map(str::to_owned)
        }) else {
            return false;
        };
        let before = before.as_str();
        if before.is_empty() {
            return true;
        }
        let ends = town
            .char_indices()
            .filter(|(at, _)| *at == 0 || town[..*at].ends_with(['郡', '市']))
            .map(|(at, _)| &town[at..]);
        ends_with_place(before, town.as_str())
            || (before.chars().count() >= 2 && town.ends_with(before))
            || ends.into_iter().any(|end| {
                let stem = end.strip_suffix(['市', '区', '町', '村']).unwrap_or(end);
                [end, stem]
                    .into_iter()
                    .any(|name| name.chars().count() >= 2 && ends_with_place(before, name))
            })
    }

    fn reads_right(&self, hit: &TextSearchHit) -> bool {
        let matched = hit.matched;
        let scope = [matched.locality, matched.region, matched.postcode];
        matched.housenumber == Some(PartMatch::Matched)
            && matched.street == Some(PartMatch::Matched)
            && scope.contains(&Some(PartMatch::Matched))
            && [
                matched.locality,
                matched.region,
                matched.postcode,
                matched.unit,
                matched.country,
            ]
            .into_iter()
            .flatten()
            .all(|part| part == PartMatch::Matched)
    }

    fn matches_written(&self, hit: &TextSearchHit) -> bool {
        hit.record.layer == Layer::Address.as_str()
            && !hit.fallback
            && hit.record.point.is_some_and(|point| {
                matches!(
                    point.precision,
                    PointPrecision::Point | PointPrecision::Centroid
                )
            })
            && hit
                .record
                .address
                .housenumber
                .as_deref()
                .is_some_and(|stored| {
                    if self.french {
                        return hit.features.country
                            == crate::parse::lattice::CountryCode::parse("FR")
                            && stored
                                .split_whitespace()
                                .collect::<String>()
                                .eq_ignore_ascii_case(&self.number);
                    }
                    self.matches_number(stored)
                        && self.unit_match(hit.record.address.unit.as_deref())
                            != Some(PartMatch::Unmatched)
                        && hit
                            .record
                            .address
                            .street
                            .as_deref()
                            .is_some_and(|street| written_street(&self.prefix, street))
                })
    }
}

static FRENCH_SUFFIX: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?i)\A\s*([0-9]{1,8})\s+(bis|ter|quater|quinquies)(\s+\p{L}.*)\z")
        .expect("valid French house-number suffix pattern")
});

pub(super) fn is_french_suffix(letters: &[char]) -> bool {
    ["quater", "quinquies"].iter().any(|suffix| {
        letters.len() == suffix.len()
            && letters
                .iter()
                .map(char::to_ascii_lowercase)
                .eq(suffix.chars())
    })
}

pub(super) fn french_variant(
    query: &str,
    layer: Option<&str>,
    first: Option<&TextSearchHit>,
) -> Option<AddressVariant> {
    if layer.is_some_and(|layer| layer != Layer::Address.as_str())
        || first.is_some_and(|hit| {
            !hit.fallback
                && hit.record.layer == Layer::Address.as_str()
                && hit.matched.housenumber == Some(PartMatch::Matched)
                && hit.matched.street == Some(PartMatch::Matched)
                && ![
                    hit.matched.locality,
                    hit.matched.postcode,
                    hit.matched.region,
                    hit.matched.country,
                ]
                .contains(&Some(PartMatch::Unmatched))
        })
    {
        return None;
    }
    let captures = FRENCH_SUFFIX.captures(query)?;
    let number = format!("{}{}", &captures[1], captures[2].to_ascii_lowercase());
    Some(AddressVariant {
        query: format!("{number}{}", &captures[3]),
        number,
        prefix: String::new(),
        unit: None,
        french: true,
        witnessed: None,
        ambiguous: false,
        partial: false,
        streets: Vec::new(),
    })
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub(super) enum NumberMatch {
    None,
    Far,
    Near,
    Base,
    Whole,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub(super) struct WrittenMatch {
    pub(super) town: bool,
    pub(super) street: bool,
    pub(super) small_area: bool,
    pub(super) number: NumberMatch,
}

impl WrittenMatch {
    const NONE: Self = Self {
        town: false,
        street: false,
        small_area: false,
        number: NumberMatch::None,
    };

    pub(super) const AREA: Self = Self {
        town: true,
        street: true,
        ..Self::NONE
    };

    pub(super) fn on_street(self) -> bool {
        self.town && self.street
    }

    pub(super) fn below_area(self) -> bool {
        self.number <= NumberMatch::Far
    }
}

pub(super) fn written_match(
    query: &str,
    readings: &[AddressVariant],
    hit: &TextSearchHit,
) -> WrittenMatch {
    if hit.record.layer != Layer::Address.as_str() || hit.fallback {
        return WrittenMatch::NONE;
    }
    let written = compact(query).unwrap_or_default();
    readings
        .iter()
        .filter(|reading| !reading.partial)
        .map(|reading| reading.written_match(&written, hit))
        .max()
        .unwrap_or(WrittenMatch::NONE)
}

impl AddressVariant {
    fn written_match(&self, written: &str, hit: &TextSearchHit) -> WrittenMatch {
        let address = &hit.record.address;
        let street = [&address.street, &address.place]
            .into_iter()
            .flatten()
            .chain(&address.areas)
            .find(|name| written_street(&self.prefix, name));
        let town = match (address.locality.as_deref(), street) {
            (None, street) => street.is_some(),
            (Some(town), Some(street)) => self.town_before(street, town),
            (Some(town), None) => names_town(&self.prefix, town),
        };
        let number = match (street, address.housenumber.as_deref()) {
            (Some(_), Some(stored))
                if self.matches_number(stored)
                    && self.unit_match(address.unit.as_deref()) != Some(PartMatch::Unmatched) =>
            {
                NumberMatch::Whole
            }
            (Some(_), Some(stored)) if self.number_distance(stored).0 == 0 => NumberMatch::Base,
            (Some(_), Some(stored)) if self.number_distance(stored).0 <= super::NEAR_NUMBERS => {
                NumberMatch::Near
            }
            (Some(_), Some(_)) => NumberMatch::Far,
            _ => NumberMatch::None,
        };
        let deeper = street
            .and_then(|street| compact(street))
            .and_then(|street| {
                written
                    .find(&street)
                    .map(|at| &written[at + street.len()..])
            })
            .unwrap_or_default();
        let small_area = address.areas.iter().any(|area| {
            compact(area).is_some_and(|area| !area.is_empty() && deeper.contains(&area))
        });
        WrittenMatch {
            town,
            street: street.is_some(),
            small_area,
            number,
        }
    }

    fn town_before(&self, street: &str, town: &str) -> bool {
        let Some(street) = compact(street) else {
            return false;
        };
        area_ends(&self.prefix).into_iter().any(|prefix| {
            compact(prefix)
                .and_then(|prefix| prefix.strip_suffix(street.as_str()).map(str::to_owned))
                .is_some_and(|before| before.is_empty() || names_town(&before, town))
        })
    }
}

pub(super) fn place_texts(text: &str) -> Vec<&str> {
    let text = text.trim_end();
    let mut cuts = text
        .char_indices()
        .map(|(at, _)| at)
        .filter(|at| {
            *at > 0
                && PLACE_MARKERS
                    .lines()
                    .filter_map(|line| line.strip_prefix('-'))
                    .any(|marker| text[..*at].ends_with(marker))
        })
        .collect::<Vec<_>>();
    cuts.insert(0, 0);
    cuts.push(text.len());
    let mut texts = cuts[1..cuts.len() - 1]
        .iter()
        .rev()
        .map(|at| &text[..*at])
        .collect::<Vec<_>>();
    texts.push(text);
    texts.extend(cuts.windows(2).map(|pair| &text[pair[0]..pair[1]]));
    texts.retain(|part| part.chars().count() >= 2);
    let mut seen = Vec::<&str>::new();
    texts.retain(|part| {
        let fresh = !seen.contains(part);
        seen.push(part);
        fresh
    });
    texts
}

pub(super) fn ends_in_town(text: &str, town: &str) -> bool {
    let (Some(text), Some(town)) = (compact(text), compact(town)) else {
        return false;
    };
    town.char_indices()
        .filter(|(at, _)| *at == 0 || town[..*at].ends_with(['郡', '市']))
        .map(|(at, _)| &town[at..])
        .any(|end| end.chars().count() >= 2 && text.ends_with(end))
}

pub(super) fn names_town(text: &str, town: &str) -> bool {
    let (Some(text), Some(town)) = (compact(text), compact(town)) else {
        return false;
    };
    town.char_indices()
        .filter(|(at, _)| *at == 0 || town[..*at].ends_with(['郡', '市']))
        .map(|(at, _)| &town[at..])
        .any(|end| end.chars().count() >= 2 && text.contains(end))
}

static NUMBER: LazyLock<Regex> = LazyLock::new(|| {
    let pattern = |role| {
        markers()
            .filter(|(position, _)| *position == role || *position == "both")
            .map(|(_, marker)| regex::escape(marker))
            .collect::<Vec<_>>()
            .join("|")
    };
    let separators = pattern("separator");
    let endings = pattern("terminal");
    Regex::new(&format!(
        r"{DIGITS}(?:\s*(?:{separators}|{DASH}|[ー−])\s*{DIGITS}){{0,3}}(?:\s*(?:{endings}))?"
    ))
    .expect("valid number marker lexicon")
});
static SUBDIVISION: LazyLock<Regex> = LazyLock::new(|| {
    let markers = SUBDIVISIONS
        .lines()
        .filter(|line| !line.is_empty() && !line.starts_with('#'))
        .map(regex::escape)
        .collect::<Vec<_>>()
        .join("|");
    Regex::new(&format!(r"(?:第?{DIGITS})?(?:{markers})\z")).expect("valid subdivision markers")
});
static SUBDIVISION_START: LazyLock<Regex> = LazyLock::new(|| {
    let markers = SUBDIVISIONS
        .lines()
        .filter(|line| !line.is_empty() && !line.starts_with('#'))
        .map(regex::escape)
        .collect::<Vec<_>>()
        .join("|");
    Regex::new(&format!(r"\A(?:{markers})")).expect("valid subdivision markers")
});
static FIELD_NAME: LazyLock<Regex> =
    LazyLock::new(|| Regex::new("大?字").expect("valid field name marker"));
const MAX_VARIANTS: usize = 8;

pub(super) fn signed_unit(after: &str) -> Option<&str> {
    after
        .trim_start()
        .strip_prefix('#')?
        .trim_start()
        .split(|character: char| {
            !(character.is_alphanumeric()
                || number_joiner(character)
                || matches!(character, '.' | '_'))
        })
        .next()
        .filter(|unit| unit.starts_with(char::is_alphanumeric))
}

pub(super) fn address_variants(query: &str) -> Vec<AddressVariant> {
    let mut variants = Vec::<AddressVariant>::new();
    variants.extend(alternate(query));
    if !query.chars().any(crate::parse::lattice::is_unspaced) {
        return variants;
    }
    let Some(number) = NUMBER.find_iter(query).find(|number| {
        let after = &query[number.end()..];
        !numbered_area::starts_with_marker(after)
            && !SUBDIVISION_START.is_match(after)
            && !after.starts_with(char::is_numeric)
            && !after.trim_start().starts_with(|character| {
                matches!(character, 'ー' | '−') || number_joiner(character)
            })
            && query[..number.start()]
                .trim_end()
                .ends_with(crate::parse::lattice::is_unspaced)
    }) else {
        return variants;
    };
    let groups = number
        .as_str()
        .split(|c: char| !c.is_numeric())
        .filter_map(search_key)
        .collect::<Vec<_>>();
    let before = query[..number.start()].trim_end();
    let unit = signed_unit(&query[number.end()..]);
    let mut names = Vec::new();
    if let Some(field) = FIELD_NAME
        .find_iter(before)
        .filter(|field| field.as_str() == "字")
        .last()
    {
        let area = &before[..field.start()];
        names.push(area.to_owned());
        names.push(FIELD_NAME.replace_all(area, "").into_owned());
    }
    names.push(before.to_owned());
    names.push(FIELD_NAME.replace_all(before, "").into_owned());
    names.dedup();
    let mut readings = Vec::<(String, &[String])>::new();
    for name in &names {
        let numbered = groups.len() >= 2
            && groups[0].len() <= 2
            && !groups[0].starts_with('0')
            && !name.ends_with(numbered_area::first_marker());
        if numbered {
            let area = format!("{name}{}{}", groups[0], numbered_area::first_marker());
            readings.push((area, &groups[1..]));
        }
        readings.push((name.clone(), &groups[..]));
    }
    let lots = readings
        .iter()
        .filter(|(_, groups)| groups.len() >= 2)
        .map(|(name, groups)| (name.clone(), &groups[..groups.len() - 1]))
        .collect::<Vec<_>>();
    let whole = readings.len();
    readings.extend(lots);
    for (at, (name, groups)) in readings.into_iter().enumerate() {
        let mut variant = AddressVariant::new(&name, groups.join(" "));
        if let Some(unit) = unit {
            variant.unit = Some(unit.to_owned());
            variant.query = format!("{name}{}", variant.written_number());
        }
        variant.partial = at >= whole;
        if variants.len() < MAX_VARIANTS && !variants.iter().any(|v| v.query == variant.query) {
            variants.push(variant);
        }
    }
    variants
}

static PARCEL_NUMBER: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(&format!(
        r"地番|{DIGITS}\s*番地|{DIGITS}\s*番\s*{DIGITS}\s*(?P<end>号|號)?"
    ))
    .expect("valid parcel number pattern")
});

pub(super) fn written_as_house(query: &str) -> bool {
    PARCEL_NUMBER
        .captures_iter(query)
        .any(|found| found.name("end").is_some())
}

static SMALL_AREA: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(&format!(
        r"(?:\A|[^大])字(?P<name>[^0-9０-９\s]+?)(?:{DIGITS}|[甲乙丙丁]|\z)"
    ))
    .expect("valid small area pattern")
});

const JAPANESE_PREFECTURES: &str = "北海道 青森県 岩手県 宮城県 秋田県 山形県 福島県
茨城県 栃木県 群馬県 埼玉県 千葉県 東京都 神奈川県
新潟県 富山県 石川県 福井県 山梨県 長野県 岐阜県 静岡県 愛知県
三重県 滋賀県 京都府 大阪府 兵庫県 奈良県 和歌山県
鳥取県 島根県 岡山県 広島県 山口県
徳島県 香川県 愛媛県 高知県
福岡県 佐賀県 長崎県 熊本県 大分県 宮崎県 鹿児島県 沖縄県";

pub(super) fn is_prefecture(name: &str) -> bool {
    JAPANESE_PREFECTURES
        .split_whitespace()
        .any(|prefecture| prefecture == name.trim())
}

pub(super) fn stated_prefecture(text: &str) -> Option<&'static str> {
    let text = text.trim_start();
    let text = text
        .strip_prefix("日本")
        .unwrap_or(text)
        .trim_start_matches(|c: char| c.is_whitespace() || matches!(c, ',' | '、' | '，'));
    JAPANESE_PREFECTURES
        .split_whitespace()
        .find(|prefecture| text.starts_with(prefecture))
}

pub(super) fn named_small_area(query: &str, hits: Vec<TextSearchHit>) -> Vec<TextSearchHit> {
    let key = |text: &str| search_key(text).map(|key| key.replace(' ', ""));
    let written = key(query).unwrap_or_default();
    let named =
        |hit: &TextSearchHit| {
            hit.record.address.areas.iter().any(|area| {
                key(area).is_some_and(|area| !area.is_empty() && written.contains(&area))
            })
        };
    if hits.iter().any(named) {
        return hits.into_iter().filter(named).collect();
    }
    if SMALL_AREA.is_match(query) {
        return hits
            .into_iter()
            .filter(|hit| hit.record.address.areas.is_empty())
            .collect();
    }
    hits
}

const SAME_ADDRESS_M: f64 = 100.0;

#[derive(Clone)]
struct WrittenAddress {
    text: String,
    point: Option<[f64; 2]>,
}

impl WrittenAddress {
    fn same(&self, other: &Self) -> bool {
        self.text == other.text
            && match (self.point, other.point) {
                (Some([lon, lat]), Some([other_lon, other_lat])) => {
                    crate::util::geo::haversine_m(lon, lat, other_lon, other_lat) <= SAME_ADDRESS_M
                }
                _ => true,
            }
    }
}

fn written_address(hit: &TextSearchHit) -> WrittenAddress {
    let address = &hit.record.address;
    WrittenAddress {
        text: [&address.housenumber, &address.street, &address.locality]
            .into_iter()
            .map(|part| part.as_deref().and_then(search_key).unwrap_or_default())
            .collect::<Vec<_>>()
            .join("|"),
        point: hit.record.point.map(|point| [point.lon, point.lat]),
    }
}

pub(super) fn address_variant(query: &str) -> Option<AddressVariant> {
    let area = compact_numbered_area(query);
    let written = area.as_deref().unwrap_or(query);
    alternate(written).or_else(|| {
        let area = area?;
        let suffix = COMPOUND_END.find(&area)?;
        let prefix = &area[..suffix.start()];
        if ends_with_number_continuation(prefix.trim_end()) {
            return None;
        }
        Some(AddressVariant::new(prefix, search_key(suffix.as_str())?))
    })
}

fn compact_numbered_area(query: &str) -> Option<String> {
    let query = query.trim_end();
    let normalized = numbered_area::in_digits(query);
    if normalized != query {
        return Some(normalized);
    }
    let parts = COMPACT_NUMBER.captures(query)?;
    let number = parts.get(0)?;
    let prefix = &query[..number.start()];
    if !prefix.ends_with(crate::parse::lattice::is_unspaced) || parts[1].starts_with(['0', '０']) {
        return None;
    }
    Some(format!(
        "{prefix}{}{}{}-{}",
        &parts[1],
        numbered_area::first_marker(),
        &parts[2],
        &parts[3]
    ))
}

static COMPACT_NUMBER: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"([0-9０-９]{1,2})[-－‐‑–]([0-9０-９]{1,8})[-－‐‑–]([0-9０-９]{1,8})\z")
        .expect("valid compact number pattern")
});

static COMPOUND_END: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(&format!(r"{DIGITS}(?:{DASH}{DIGITS}){{1,3}}\z"))
        .expect("valid compound end pattern")
});

fn alternate(query: &str) -> Option<AddressVariant> {
    if !markers().any(|(_, marker)| query.contains(marker)) {
        return None;
    }
    let query = query.trim_end();
    let suffix = QUERY_NUMBER.find(query)?;
    let prefix = &query[..suffix.start()];
    let preceding = prefix.trim_end();
    if ends_with_number_continuation(preceding)
        || markers().any(|(_, marker)| preceding.ends_with(marker))
        || !markers().any(|(_, marker)| suffix.as_str().contains(marker))
    {
        return None;
    }
    let number = search_key(
        suffix
            .as_str()
            .split(|c: char| !c.is_numeric())
            .filter(|group| !group.is_empty())
            .collect::<Vec<_>>()
            .join("-")
            .as_str(),
    )?;
    if !number.contains(' ') {
        return None;
    }
    Some(AddressVariant::new(prefix, number))
}

fn ends_with_number_continuation(text: &str) -> bool {
    text.ends_with(|character: char| character.is_numeric() || number_joiner(character))
}

fn number_joiner(character: char) -> bool {
    "-‐‑–－/／".contains(character)
}

pub(super) fn lead(number: &str) -> Option<u64> {
    search_key(number)?.split(' ').next()?.parse().ok()
}

fn ends_with_place(text: &str, name: &str) -> bool {
    text.strip_suffix(name).is_some_and(|before| {
        before.is_empty()
            || PLACE_MARKERS
                .lines()
                .filter_map(|line| line.strip_prefix('-'))
                .any(|marker| before.ends_with(marker))
    })
}

fn compact(text: &str) -> Option<String> {
    search_key(&FIELD_NAME.replace_all(&numbered_area::in_digits(text), "")).map(|key| {
        key.chars()
            .filter(|character| *character != ' ')
            .map(|character| match character {
                'ヶ' => 'ケ',
                other => other,
            })
            .collect()
    })
}

pub(super) fn written_street(prefix: &str, street: &str) -> bool {
    compact(street).is_some_and(|street| {
        area_ends(prefix)
            .iter()
            .any(|prefix| compact(prefix).is_some_and(|prefix| prefix.ends_with(&street)))
    })
}

fn area_ends(text: &str) -> Vec<&str> {
    let text = text.trim_end();
    let mut ends = vec![text];
    if let Some(found) = SUBDIVISION.find(text)
        && found.start() > 0
    {
        ends.push(&text[..found.start()]);
    }
    ends
}

fn same_number(stored: &str, reading: &str) -> bool {
    STORED_NUMBER.is_match(stored) && search_key(stored).as_deref() == Some(reading)
}

pub(super) fn allows_retry<'a>(
    layer: Option<&str>,
    hits: impl Iterator<Item = &'a TextSearchHit>,
) -> bool {
    layer.is_none_or(|layer| layer == Layer::Address.as_str())
        && !hits.into_iter().any(|hit| {
            !hit.fallback
                && hit.matched.housenumber == Some(PartMatch::Matched)
                && hit.matched.street == Some(PartMatch::Matched)
                && ![hit.matched.locality, hit.matched.region, hit.matched.unit]
                    .contains(&Some(PartMatch::Unmatched))
        })
}

#[cfg(test)]
mod tests {
    use super::{
        address_variants, alternate, ends_in_town, french_variant, place_texts, same_number,
        written_as_house, written_street,
    };

    #[test]
    fn french_retry_joins_only_a_leading_detached_house_suffix() {
        let variant =
            french_variant("  6 BIS Rue du Mont, Jouhe", None, None).expect("leading number");
        assert_eq!(variant.query, "6bis Rue du Mont, Jouhe");
        assert!(french_variant("6bis Rue du Mont", None, None).is_none());
        assert!(french_variant("1 Rue du 8 bis Mars", None, None).is_none());
        assert!(french_variant("6 bis Rue du Mont", Some("street"), None).is_none());
    }

    #[test]
    fn only_reads_the_final_number_expression() {
        for (query, rewritten, number) in [
            ("安中町９丁目１番１２号", "安中町９丁目1-12", "1 12"),
            ("三民路二段26號之5", "三民路二段26-5", "26 5"),
            (
                "달구벌대로530길 145-2번지",
                "달구벌대로530길 145-2",
                "145 2",
            ),
        ] {
            let variant = alternate(query).expect(query);
            assert_eq!(variant.query, rewritten);
            assert_eq!(variant.number, number);
        }
        for query in [
            "달구벌대로530길 145-2",
            "安中町9丁目1番12号 建物",
            "三民路二段26號之",
            "三民路二段26號",
            "ул. Вавилова, 81 корпус 2",
            "Town 11/4號",
            "Town 123456789號",
            "Town 1番2番3番4番5号",
        ] {
            assert!(alternate(query).is_none(), "{query}");
        }
    }

    #[test]
    fn corroboration_distinguishes_other_number_formats() {
        assert!(same_number("１－１２", "1 12"));
        for stored in ["1/12", "1 12", "12-1", "1-12;2", "1-12A"] {
            assert!(!same_number(stored, "1 12"), "{stored}");
        }
    }

    #[test]
    fn number_recovery_preserves_signed_units_and_rejects_slash_continuations() {
        let query = "高槻市大蔵司二丁目1-12 #7";
        let variants = address_variants(query);
        let full = variants
            .iter()
            .find(|variant| !variant.partial)
            .expect("written number");
        assert_eq!(full.query, query);
        assert_eq!(
            full.unit_match(Some("7")),
            Some(crate::api::PartMatch::Matched)
        );
        assert_eq!(
            full.unit_match(Some("9")),
            Some(crate::api::PartMatch::Unmatched)
        );
        assert_eq!(
            full.unit_match(Some("7-2")),
            Some(crate::api::PartMatch::Unmatched)
        );
        assert!(variants.into_iter().flat_map(|variant| variant.into_stored(|street| u64::from(street == "大蔵司2丁目"))).all(|variant| variant.query.ends_with(" #7")));
        for query in ["高槻市大蔵司二丁目1-12/7", "高槻市大蔵司二丁目1-12 ／7"] {
            assert_eq!(address_variants(query).len(), 0, "{query}");
        }
    }

    #[test]
    fn recovery_preserves_the_complete_written_unit() {
        let query = "高槻市大蔵司二丁目1-12 #7-2";
        let variants = address_variants(query);
        let full = variants
            .iter()
            .find(|variant| !variant.partial)
            .expect("written number");
        assert_eq!(full.query, query);
        assert_eq!(
            full.clone()
                .into_stored(|street| u64::from(street == "大蔵司2丁目"))[0]
                .query,
            "高槻市大蔵司2丁目1-12 #7-2",
        );
        for (stored, expected) in [
            ("7-2", crate::api::PartMatch::Matched),
            ("Unit 7-2", crate::api::PartMatch::Matched),
            ("7", crate::api::PartMatch::Unmatched),
            ("7-3", crate::api::PartMatch::Unmatched),
        ] {
            assert_eq!(full.unit_match(Some(stored)), Some(expected), "{stored}");
        }
    }

    #[test]
    fn corroboration_keeps_the_written_street() {
        assert!(written_street("東京都品川区東大井5丁目", "東大井５丁目"));
        assert!(!written_street("北海道帯広市東９条南１２丁目", "９条"));
    }

    #[test]
    fn tells_a_house_number_from_a_parcel_number() {
        for query in ["安中町９丁目１番１２号", "竹田新町1番14号"] {
            assert!(written_as_house(query), "{query}");
        }
        for query in [
            "大阪府高槻市大蔵司２丁目１６９番１３２",
            "上弁財町２８２４番１",
            "箱田町1142番地1",
            "山梨県甲府市武田３丁目４１５番",
            "千代田3-30-3",
            "高知県佐川町乙2166",
            "Queen Street 12",
        ] {
            assert!(!written_as_house(query), "{query}");
        }
    }

    #[test]
    fn cuts_a_text_at_its_stated_places() {
        assert_eq!(
            place_texts("高知県佐川町乙"),
            ["高知県佐川町", "高知県", "高知県佐川町乙", "佐川町", "乙"]
                .into_iter()
                .filter(|text| text.chars().count() >= 2)
                .collect::<Vec<_>>()
        );
        assert_eq!(
            place_texts("石川県宝達志水町"),
            ["石川県", "石川県宝達志水町", "宝達志水町"]
        );
    }

    #[test]
    fn a_town_ends_the_stated_text() {
        assert!(ends_in_town("高知県佐川町", "佐川町"));
        assert!(ends_in_town("高知県佐川町", "高岡郡佐川町"));
        assert!(ends_in_town("宮城県仙台市", "仙台市"));
        assert!(!ends_in_town("福岡県", "福岡"));
        assert!(!ends_in_town("福岡県春日市桜ケ丘", "春日市"));
        assert!(!ends_in_town("石川県宝達志水町", "町"));
    }
}
