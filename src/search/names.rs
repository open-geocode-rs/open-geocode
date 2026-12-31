use std::collections::BTreeSet;

use crate::{geo::nearest_lon_within, record::place_rank};

use super::*;

pub(super) fn fineness(label: Label) -> u8 {
    match label {
        Label::Postcode => 0,
        Label::Locality => 1,
        Label::Region => 2,
        Label::Country => 3,
        _ => 4,
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub(super) enum Naming {
    AsWritten,
    Whole,
    BarType,
    Misspelt,
    InPart,
    OtherType,
    None,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub(super) enum Placing {
    Placed,
    Coarser,
    ByLonger,
    Not,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub(super) enum PlacedBy {
    Whole,
    BarType,
    Unknown,
}

#[derive(Debug, Clone)]
struct Part {
    key: String,
    label: Label,
    areas: HashSet<RowIndex>,
    area_layers: HashSet<Layer>,
    longer: RefCell<HashMap<RowIndex, bool>>,
    naming: RefCell<HashMap<(RowIndex, Option<Layer>), Naming>>,
    named: Vec<RowIndex>,
    postcode: Option<QueryPostcode>,
    postcode_evidence: RefCell<HashMap<RowIndex, PostcodeEvidence>>,
    stating: Vec<StatingAddress>,
    stating_others: Vec<StatingAddress>,
}

#[derive(Debug, Clone)]
struct StatingAddress {
    street: String,
    point: [f64; 2],
}

#[derive(Debug, Clone, Copy)]
struct PostcodeEvidence {
    standing: Option<Standing>,
    point: Option<[f64; 2]>,
}

impl Part {
    fn names_anything(&self) -> bool {
        !self.areas.is_empty() || !self.named.is_empty()
    }

    fn admit(&mut self, hit: TextSearchHit, found: &mut Vec<TextSearchHit>) {
        if !self.named.contains(&hit.record_id) {
            self.named.push(hit.record_id);
        }
        if !found.iter().any(|held| held.record_id == hit.record_id) {
            found.push(hit);
        }
    }

    fn may_name_a_street(&self) -> bool {
        matches!(self.label, Label::Street | Label::Other)
    }
}

#[derive(Debug)]
pub(super) struct NameOrder {
    parts: Vec<Part>,
    found: Vec<TextSearchHit>,
    holding_found: HashSet<RowIndex>,
    written: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
struct Keys {
    unnamed: bool,
    placing: Placing,
    contradicted: bool,
    other_type: bool,
    postcode: Standing,
    naming: Naming,
    placed_by: PlacedBy,
    renown: Option<Renown>,
    size: u8,
}

impl Keys {
    const UNNAMED: Self = Self {
        unnamed: true,
        placing: Placing::Placed,
        contradicted: false,
        other_type: false,
        postcode: Standing::Own,
        naming: Naming::None,
        placed_by: PlacedBy::Whole,
        renown: None,
        size: u8::MAX,
    };
}

impl NameOrder {
    pub(super) fn judge_found(
        &mut self,
        mut judge: impl FnMut(&TextSearchHit) -> Result<Placement>,
        mut tier: impl FnMut(RowIndex) -> Result<Option<PlaceLayer>>,
    ) -> Result<()> {
        let mut judged = Vec::with_capacity(self.found.len());
        for hit in &self.found {
            judged.push((judge(hit)?, tier(hit.record_id)?));
        }
        let finest = judged.iter().filter_map(|(_, tier)| *tier).max();
        let contradicted = finest.is_some()
            && judged
                .iter()
                .filter(|(_, tier)| *tier == finest)
                .all(|(placement, _)| placement.is_outside());
        for (hit, (placement, tier)) in self.found.iter_mut().zip(judged) {
            if !(contradicted && tier == finest) {
                hit.placement = placement;
            }
        }
        Ok(())
    }
}

impl TextSearcher {
    pub(super) fn name_order(
        &self,
        query_text: &str,
        pieces: &[Tagged],
        filters: &Filters<'_>,
        focus: Option<[f64; 2]>,
        request: &Request,
    ) -> Result<Option<NameOrder>> {
        let mut parts = Vec::new();
        let mut found = Vec::<TextSearchHit>::new();
        let fields = readings::query_fields(query_text, pieces, |piece, _, _| piece.token.clone());
        if let [first, next, rest @ ..] = fields.as_slice()
            && next.iter().any(|(_, label)| *label == Label::Locality)
            && rest
                .iter()
                .flatten()
                .any(|(_, label)| *label == Label::Region)
        {
            let words = field_words(first);
            let unit = matches!(first.first(), Some((_, Label::Unit)))
                && words.len() == 2
                && unit_in(&words, 0) == Some(0);
            let descriptor = matches!(first.as_slice(), [(words, Label::Other)]
                if words.len() == 1 && self.tagger.dictionaries().is_street_type(&words[0]));
            if unit || descriptor {
                return Ok(None);
            }
        }
        let mut fields = fields.into_iter().peekable();
        while let Some(field) = fields.next() {
            if let Some(next) = fields.peek()
                && let Some((part, hits)) =
                    self.literal_comma_locality(&field, next, filters, focus, request)?
            {
                fields.next();
                for hit in hits {
                    push_new_record(&mut found, hit);
                }
                parts.push(part);
                continue;
            }
            let mut runs = Vec::new();
            for (words, label) in &field {
                runs.extend(self.part(words, *label, filters, focus, request)?);
            }
            let mut naming_whole = 0;
            for run in &runs {
                naming_whole += usize::from(self.names_whole(run)?);
            }
            let whole = if runs.len() > 1 {
                let words = field_words(&field);
                let label = field
                    .iter()
                    .max_by_key(|(words, _)| words.len())
                    .map_or(Label::Other, |(_, label)| *label);
                self.part(&words, label, filters, focus, request)?
            } else {
                None
            };
            let field_parts = match whole {
                Some(whole) if naming_whole < 2 || self.names_whole(&whole)? => vec![whole],
                _ => runs,
            };
            for (part, hits) in field_parts {
                for hit in hits {
                    push_new_record(&mut found, hit);
                }
                parts.push(part);
            }
        }
        let mut stated = Vec::new();
        for (at, part) in parts.iter().enumerate() {
            match (&part.postcode, part.label) {
                (Some(postcode), _) => stated.extend(
                    postcode
                        .known_areas()
                        .iter()
                        .filter_map(|area| area.points.first())
                        .map(|&point| (Some(point), Vec::new(), Some(at))),
                ),
                (None, Label::Locality) => stated.push((
                    focus,
                    part.key.split_whitespace().map(String::from).collect(),
                    None,
                )),
                _ => {}
            }
        }
        let streets = Filters::new(
            filters.layer.or(Some(Layer::Street.as_str())),
            filters.countries,
            filters.bbox,
        );
        let mut near_postcode = Vec::new();
        for (near, within, postcode) in &stated {
            for (at, part) in parts.iter_mut().enumerate() {
                if !part.may_name_a_street() {
                    continue;
                }
                for hit in self.records_named(&part.key, &streets, *near, within, true, request)? {
                    match postcode {
                        Some(by) => near_postcode.push((at, *by, hit)),
                        None => part.admit(hit, &mut found),
                    }
                }
            }
        }
        let addresses = Filters::new(
            Some(Layer::Address.as_str()),
            filters.countries,
            filters.bbox,
        );
        let on_street = |asked: &str, near, within: &[String]| {
            self.place_search(request).by_name(
                asked,
                asked,
                &addresses,
                near,
                NAMED_WINDOW,
                within,
                &[],
            )
        };
        let address = |street: &str, record| -> Result<StatingAddress> {
            let (_, lon, lat) = self.pack.records().point(record)?;
            Ok(StatingAddress {
                street: street.to_owned(),
                point: [lon, lat],
            })
        };
        let street_keys = parts
            .iter()
            .filter(|part| part.may_name_a_street())
            .flat_map(|part| self.asked_keys(&part.key))
            .collect::<BTreeSet<_>>();
        for part in &mut parts {
            let Some(postcode) = &part.postcode else {
                continue;
            };
            let within = part
                .key
                .split_whitespace()
                .map(String::from)
                .collect::<Vec<_>>();
            let mut gathered = HashSet::new();
            for asked in &street_keys {
                for (hit, by_name) in on_street(asked, focus, &within)? {
                    if self.postcodes().postcode_standing(&hit, postcode)? != Some(Standing::Own) {
                        continue;
                    }
                    let Some(street) = hit.record.address.street.as_deref().and_then(search_key)
                    else {
                        continue;
                    };
                    if !gathered.insert(hit.record_id) {
                        continue;
                    }
                    for record in hit.record_id..hit.record_id + by_name.grouped {
                        part.stating.push(address(&street, record)?);
                    }
                }
            }
            let mut seen = HashSet::new();
            for near in postcode
                .known_areas()
                .iter()
                .filter_map(|area| area.points.first())
            {
                for asked in &street_keys {
                    for (hit, by_name) in on_street(asked, Some(*near), &[])? {
                        let Some(street) =
                            hit.record.address.street.as_deref().and_then(search_key)
                        else {
                            continue;
                        };
                        for record in hit.record_id..hit.record_id + by_name.grouped {
                            if !seen.insert(record) {
                                continue;
                            }
                            let stated = self.pack.records().postcodes(record)?;
                            if !stated.is_empty()
                                && !stated
                                    .iter()
                                    .filter_map(|own| {
                                        crate::pack::text_index::compact_postcode(own)
                                    })
                                    .any(|own| postcode.holds(&own))
                            {
                                part.stating_others.push(address(&street, record)?);
                            }
                        }
                    }
                }
            }
        }
        for (at, by, hit) in near_postcode {
            if matches!(
                self.postcode_places(&parts[by], hit.record_id)?.standing,
                Some(Standing::Own | Standing::Taken)
            ) {
                parts[at].admit(hit, &mut found);
            }
        }
        if !parts.iter().any(Part::names_anything) {
            return Ok(None);
        }
        let mut holding_found = HashSet::new();
        for hit in &found {
            holding_found.extend(self.areas_holding(hit.record_id)?);
        }
        Ok(Some(NameOrder {
            parts,
            holding_found,
            found,
            written: format!(" {} ", exact_key(query_text).unwrap_or_default()),
        }))
    }

    fn literal_comma_locality(
        &self,
        left: &[(Vec<String>, Label)],
        right: &[(Vec<String>, Label)],
        filters: &Filters<'_>,
        focus: Option<[f64; 2]>,
        request: &Request,
    ) -> Result<Option<(Part, Vec<TextSearchHit>)>> {
        let left = field_words(left);
        let right = field_words(right);
        let joined = [&left[..], &right[..]].concat();
        let Some(key) = lattice::dictionary_key(&joined.join(" ")) else {
            return Ok(None);
        };
        if !self
            .tagger
            .dictionaries()
            .contains(NameField::Locality, &key)
        {
            return Ok(None);
        }
        let (Some(first), Some(last)) = (search_key(&left.join(" ")), search_key(&right.join(" ")))
        else {
            return Ok(None);
        };
        let Some((part, hits)) = self.part(&joined, Label::Locality, filters, focus, request)?
        else {
            return Ok(None);
        };
        for hit in &hits {
            if hit.record.layer == Layer::Locality.as_str()
                && self
                    .pack
                    .records()
                    .names(hit.record_id)?
                    .iter()
                    .any(|name| {
                        name.split_once(',').is_some_and(|(a, b)| {
                            search_key(a).as_deref() == Some(&first)
                                && search_key(b).as_deref() == Some(&last)
                        })
                    })
            {
                return Ok(Some((part, hits)));
            }
        }
        Ok(None)
    }

    fn names_whole(&self, (part, hits): &(Part, Vec<TextSearchHit>)) -> Result<bool> {
        for hit in hits {
            if self.part_naming(part, hit.record_id, &hit.record.layer)? == Naming::Whole {
                return Ok(true);
            }
        }
        Ok(false)
    }

    fn sought(&self, order: &NameOrder, hits: &[TextSearchHit]) -> Result<usize> {
        let mut named = Vec::with_capacity(order.parts.len());
        for (at, part) in order.parts.iter().enumerate() {
            let mut by_part = part.named.clone();
            let mut seen = by_part.iter().copied().collect::<HashSet<_>>();
            for hit in hits.iter().chain(&order.found) {
                if !seen.contains(&hit.record_id)
                    && self.part_naming(part, hit.record_id, &hit.record.layer)? <= Naming::Misspelt
                {
                    seen.insert(hit.record_id);
                    by_part.push(hit.record_id);
                }
            }
            let can_rule_out = order.parts.iter().enumerate().any(|(other, part)| {
                at != other
                    && (part.postcode.is_some() || part.area_layers.contains(&Layer::Country))
            });
            if !can_rule_out {
                named.push(by_part);
                continue;
            }
            let mut kept = Vec::with_capacity(by_part.len());
            for record in by_part {
                let (placing, postcode, _) = self.placing(order, at, record)?;
                if !self.ruled_out(order, at, record, placing, postcode)? {
                    kept.push(record);
                }
            }
            named.push(kept);
        }
        let names = |at: usize| !order.parts[at].areas.is_empty() || !named[at].is_empty();
        let mut first = None;
        for (at, part) in order.parts.iter().enumerate() {
            if !names(at) {
                continue;
            }
            first.get_or_insert(at);
            let mut holds = false;
            'others: for (other_at, other) in named.iter().enumerate() {
                if other_at == at {
                    continue;
                }
                for &record in other {
                    if self.postcode_holds(part, record)?
                        || self
                            .areas_holding(record)?
                            .iter()
                            .any(|area| part.areas.contains(area))
                    {
                        holds = true;
                        break 'others;
                    }
                }
            }
            if !holds {
                return Ok(at);
            }
        }
        Ok(first.unwrap_or_default())
    }

    fn part(
        &self,
        words: &[String],
        label: Label,
        filters: &Filters<'_>,
        focus: Option<[f64; 2]>,
        request: &Request,
    ) -> Result<Option<(Part, Vec<TextSearchHit>)>> {
        let Some(key) = search_key(&words.join(" ")) else {
            return Ok(None);
        };
        let mut areas = HashSet::new();
        for spelling in spellings(&key) {
            areas.extend(self.queries().area_rows(&spelling)?);
            if let Some(code) = country_code(&spelling) {
                areas.extend(self.pack.countries_of(code));
            }
        }
        let mut hits = self.records_named(&key, filters, focus, &[], false, request)?;
        if key.chars().any(|c| c.is_ascii_digit())
            && let Some(code) = crate::pack::text_index::compact_postcode(&key)
        {
            for record in self.postcodes().postcode_records(&[code], NAMED_WINDOW)? {
                let summary = self.pack.record_summary(record)?;
                push_new_record(&mut hits, TextSearchHit::of_record(record, summary));
            }
        }
        let mut given = areas.iter().copied().collect::<Vec<_>>();
        given.sort_unstable();
        for record in given {
            if !hits.iter().any(|held| held.record_id == record) {
                hits.push(TextSearchHit::of_record(
                    record,
                    self.pack.record_summary(record)?,
                ));
            }
        }
        areas.extend(
            hits.iter()
                .filter(|hit| is_area(&hit.record.layer))
                .map(|hit| hit.record_id),
        );
        let area_layers = hits
            .iter()
            .filter(|hit| areas.contains(&hit.record_id))
            .filter_map(|hit| Layer::parse(&hit.record.layer))
            .collect();
        let named = hits.iter().map(|hit| hit.record_id).collect();
        let postcode = match label {
            Label::Postcode => {
                let postcode = QueryPostcode::of(words).placed();
                self.postcodes().areas(&postcode)?;
                Some(postcode)
            }
            _ => None,
        };
        Ok(Some((
            Part {
                key,
                label,
                areas,
                area_layers,
                longer: RefCell::default(),
                naming: RefCell::default(),
                named,
                postcode,
                postcode_evidence: RefCell::default(),
                stating: Vec::new(),
                stating_others: Vec::new(),
            },
            hits,
        )))
    }

    fn records_named(
        &self,
        key: &str,
        filters: &Filters<'_>,
        focus: Option<[f64; 2]>,
        within: &[String],
        other_type: bool,
        request: &Request,
    ) -> Result<Vec<TextSearchHit>> {
        let mut named = Vec::new();
        for asked in self.asked_keys(key) {
            for (hit, _) in self.place_search(request).by_name(
                &asked,
                &asked,
                filters,
                focus,
                NAMED_WINDOW,
                within,
                &[Layer::Address, Layer::Interpolation],
            )? {
                let naming = self.naming(key, hit.record_id, &hit.record.layer)?;
                if (naming <= Naming::BarType || other_type && naming == Naming::OtherType)
                    && !named
                        .iter()
                        .any(|held: &TextSearchHit| held.record_id == hit.record_id)
                {
                    named.push(hit);
                }
            }
        }
        Ok(named)
    }

    fn asked_keys(&self, key: &str) -> Vec<String> {
        let mut keys = vec![key.to_string()];
        for kind in [Kind::Area, Kind::Street] {
            keys.extend(type_free(key, kind, self.tagger.dictionaries()));
        }
        keys
    }

    fn part_naming(&self, part: &Part, record: RowIndex, layer: &str) -> Result<Naming> {
        memo_part(&part.naming, (record, Layer::parse(layer)), || {
            self.naming(&part.key, record, layer)
        })
    }

    fn naming(&self, key: &str, record: RowIndex, layer: &str) -> Result<Naming> {
        let mut best = Naming::None;
        for spelling in spellings(key) {
            best = best.min(self.naming_as(&spelling, record, layer)?);
        }
        Ok(best)
    }

    fn naming_as(&self, key: &str, record: RowIndex, layer: &str) -> Result<Naming> {
        let dictionaries = self.tagger.dictionaries();
        if is_code_of(&self.pack, dictionaries, key, record, layer) {
            return Ok(Naming::Whole);
        }
        let part = key.split_whitespace().collect::<Vec<_>>();
        let kind = Kind::of(layer);
        let part_free = kind.map_or_else(Vec::new, |kind| type_free(key, kind, dictionaries));
        let mut best = Naming::None;
        let names = self.queries().own_names(record)?;
        let postcode = if layer == Layer::Postcode.as_str() {
            search_key(&self.pack.record_summary(record)?.name)
        } else {
            None
        };
        for name in names.iter().chain(&postcode) {
            if name == key {
                return Ok(Naming::Whole);
            }
            let free = kind.map_or_else(Vec::new, |kind| type_free(name, kind, dictionaries));
            let naming = if part_free.contains(name) || free.iter().any(|free| free == key) {
                Naming::BarType
            } else if kind == Some(Kind::Street) && free.iter().any(|free| part_free.contains(free))
            {
                Naming::OtherType
            } else if part.iter().all(|word| {
                name.split_whitespace()
                    .any(|own| own == *word || typo_distance(word, own).is_some())
            }) {
                if name.split_whitespace().count() == part.len() {
                    Naming::Misspelt
                } else {
                    Naming::InPart
                }
            } else {
                Naming::None
            };
            best = best.min(naming);
        }
        Ok(best)
    }

    pub(super) fn areas_holding(&self, record: RowIndex) -> Result<Vec<RowIndex>> {
        Ok(self
            .pack
            .boundary_context(record)?
            .map(|context| {
                context
                    .admin_context
                    .entries()
                    .iter()
                    .map(|entry| entry.record_id)
                    .collect()
            })
            .unwrap_or_default())
    }

    fn placing(
        &self,
        order: &NameOrder,
        sought: usize,
        record: RowIndex,
    ) -> Result<(Placing, Standing, PlacedBy)> {
        let holding = self.areas_holding(record)?;
        let layer = self.pack.records().header(record)?.layer;
        let own = coarseness(layer.as_str());
        let mut placing = Placing::Placed;
        let mut postcode = None;
        let mut placed_by = PlacedBy::Whole;
        for (at, part) in order.parts.iter().enumerate() {
            if at == sought || !part.names_anything() {
                continue;
            }
            if part.postcode.is_some() {
                match self.postcode_places(part, record)?.standing {
                    Some(standing) => postcode = postcode.max(Some(standing)),
                    None => placed_by = placed_by.max(PlacedBy::Unknown),
                }
                continue;
            }
            let could_hold = |layer: &Layer| coarseness(layer.as_str()) < own;
            let mut held_by_kind = false;
            for &area in &holding {
                let layer = self.pack.records().header(area)?.layer;
                if could_hold(&layer) && part.area_layers.contains(&layer) {
                    held_by_kind = true;
                    break;
                }
            }
            if !held_by_kind && part.area_layers.iter().any(could_hold) {
                placed_by = placed_by.max(PlacedBy::Unknown);
                continue;
            }
            let mut best = None::<(Naming, std::cmp::Reverse<usize>, RowIndex)>;
            for &area in holding.iter().filter(|area| part.areas.contains(area)) {
                let layer = self.pack.record_summary(area)?.layer;
                let named = (
                    self.part_naming(part, area, &layer)?,
                    std::cmp::Reverse(coarseness(&layer)),
                    area,
                );
                best = Some(best.map_or(named, |held| held.min(named)));
            }
            if let Some((naming, _, held)) = best {
                if self.finer_namesake_within(order, part, naming, held, own)? {
                    placing = placing.max(Placing::Coarser);
                }
                placed_by = placed_by.max(match naming {
                    Naming::Whole => PlacedBy::Whole,
                    _ => PlacedBy::BarType,
                });
                continue;
            }
            let longer = self.placing_by_longer(part, &holding)?
                && self.part_naming(&order.parts[sought], record, layer.as_str())?
                    != Naming::OtherType;
            placing = placing.max(if longer {
                Placing::ByLonger
            } else {
                Placing::Not
            });
        }
        Ok((placing, postcode.unwrap_or(Standing::Taken), placed_by))
    }

    fn finer_namesake_within(
        &self,
        order: &NameOrder,
        part: &Part,
        naming: Naming,
        held: RowIndex,
        own: usize,
    ) -> Result<bool> {
        let held_coarseness = coarseness(&self.pack.record_summary(held)?.layer);
        for &area in part.areas.intersection(&order.holding_found) {
            let layer = self.pack.records().header(area)?.layer.as_str();
            if (held_coarseness + 1..own).contains(&coarseness(layer))
                && self.part_naming(part, area, layer)? == naming
                && self.areas_holding(area)?.contains(&held)
            {
                return Ok(true);
            }
        }
        Ok(false)
    }

    fn postcode_places(&self, part: &Part, record: RowIndex) -> Result<PostcodeEvidence> {
        memo_part(&part.postcode_evidence, record, || {
            self.postcode_evidence(part, record)
        })
    }

    fn postcode_evidence(&self, part: &Part, record: RowIndex) -> Result<PostcodeEvidence> {
        let summary = self.pack.record_summary(record)?;
        if summary.layer == Layer::Street.as_str() {
            let names = self
                .pack
                .records()
                .names(record)?
                .iter()
                .filter_map(|name| search_key(name))
                .collect::<HashSet<_>>();
            let on_line = self.numbers_on_line(record, &names, &part.stating)?;
            if let Some(point) = densest(&on_line) {
                let stretch = PostcodeArea::new(on_line, Vec::new());
                let outside = summary.point.is_some_and(|own| {
                    stretch.distance_m(own.lon, own.lat) / stretch.spread_m
                        > POSTCODE_CONTRADICTING_REACHES
                });
                return Ok(PostcodeEvidence {
                    standing: Some(Standing::Own),
                    point: outside.then_some(point),
                });
            }
            if !self
                .numbers_on_line(record, &names, &part.stating_others)?
                .is_empty()
            {
                return Ok(PostcodeEvidence {
                    standing: Some(Standing::Contradicts),
                    point: None,
                });
            }
        }
        Ok(PostcodeEvidence {
            standing: self.postcode_standing_of(part, record, summary)?,
            point: None,
        })
    }

    fn numbers_on_line(
        &self,
        record: RowIndex,
        names: &HashSet<String>,
        addresses: &[StatingAddress],
    ) -> Result<Vec<[f64; 2]>> {
        let points = addresses
            .iter()
            .filter(|address| names.contains(&address.street))
            .map(|address| address.point)
            .collect::<Vec<_>>();
        Ok(match self.spatial.project_on_line(record, &points)? {
            Some(projected) if !points.is_empty() => projected
                .into_iter()
                .zip(points)
                .filter(|((_, distance), _)| *distance <= NEIGHBOUR_STREET_RADIUS_M)
                .map(|(_, point)| point)
                .collect(),
            _ => Vec::new(),
        })
    }

    fn stated_postcode_point(
        &self,
        order: &NameOrder,
        sought: usize,
        record: RowIndex,
    ) -> Result<Option<[f64; 2]>> {
        for (at, part) in order.parts.iter().enumerate() {
            if at != sought
                && part.postcode.is_some()
                && let Some(point) = self.postcode_places(part, record)?.point
            {
                return Ok(Some(point));
            }
        }
        Ok(None)
    }

    fn postcode_standing_of(
        &self,
        part: &Part,
        record: RowIndex,
        summary: Summary,
    ) -> Result<Option<Standing>> {
        let Some(postcode) = &part.postcode else {
            return Ok(None);
        };
        let mut hit = TextSearchHit::of_record(record, summary);
        if let (Some(point), Some([west, south, east, north])) =
            (hit.record.point.as_mut(), hit.record.bbox)
        {
            let nearest = self
                .postcodes()
                .areas(postcode)?
                .iter()
                .flat_map(|area| &area.points)
                .map(|&[lon, lat]| {
                    let held = [nearest_lon_within(lon, west, east), lat.clamp(south, north)];
                    (haversine_m(lon, lat, held[0], held[1]), held)
                })
                .min_by(|left, right| left.0.total_cmp(&right.0))
                .map(|(_, held)| held);
            if let Some([lon, lat]) = nearest {
                (point.lon, point.lat) = (lon, lat);
            }
        }
        self.postcodes().postcode_standing(&hit, postcode)
    }

    fn postcode_holds(&self, part: &Part, record: RowIndex) -> Result<bool> {
        Ok(part.postcode.is_some()
            && !is_area(&self.pack.record_summary(record)?.layer)
            && self.postcode_places(part, record)?.standing == Some(Standing::Own))
    }

    fn placing_by_longer(&self, part: &Part, holding: &[RowIndex]) -> Result<bool> {
        for &area in holding {
            let held = memo_part(&part.longer, area, || self.longer_name(&part.key, area))?;
            if held {
                return Ok(true);
            }
        }
        Ok(false)
    }

    fn longer_name(&self, key: &str, area: RowIndex) -> Result<bool> {
        let words = key.split_whitespace().collect::<Vec<_>>();
        for name in self.queries().own_names(area)?.iter() {
            let own = name.split_whitespace().collect::<Vec<_>>();
            if own.len() > words.len() && words.iter().all(|word| own.contains(word)) {
                return Ok(true);
            }
        }
        Ok(false)
    }

    fn writes_a_name(&self, key: &str, hit: &TextSearchHit) -> Result<bool> {
        let dictionaries = self.tagger.dictionaries();
        let street = Kind::of(&hit.record.layer) == Some(Kind::Street);
        let written = key.split_whitespace().collect::<HashSet<_>>();
        for name in self.queries().own_names(hit.record_id)?.iter() {
            if name.split_whitespace().all(|word| {
                written.contains(word) || (street && removable_street_type(dictionaries, word))
            }) {
                return Ok(true);
            }
        }
        Ok(false)
    }

    fn written_as(&self, order: &NameOrder, record: RowIndex) -> Result<bool> {
        Ok(self.pack.records().names(record)?.iter().any(|name| {
            exact_key(name).is_some_and(|name| order.written.contains(&format!(" {name} ")))
        }))
    }

    fn ruled_out(
        &self,
        order: &NameOrder,
        sought: usize,
        record: RowIndex,
        placing: Placing,
        postcode: Standing,
    ) -> Result<bool> {
        if placing != Placing::Not {
            return Ok(false);
        }
        if postcode == Standing::Contradicts {
            return Ok(true);
        }
        let holding = self.areas_holding(record)?;
        let mut in_a_country = false;
        for &area in &holding {
            if self.pack.records().header(area)?.layer == Layer::Country {
                in_a_country = true;
                break;
            }
        }
        if !in_a_country {
            return Ok(false);
        }
        for (at, part) in order.parts.iter().enumerate() {
            if at == sought || holding.iter().any(|area| part.areas.contains(area)) {
                continue;
            }
            if part.area_layers.contains(&Layer::Country) {
                return Ok(true);
            }
        }
        Ok(false)
    }

    fn keys(&self, order: &NameOrder, sought: usize, hit: &TextSearchHit) -> Result<Keys> {
        let part = &order.parts[sought];
        let naming = match self.part_naming(part, hit.record_id, &hit.record.layer)? {
            Naming::None => return Ok(Keys::UNNAMED),
            Naming::Whole if self.written_as(order, hit.record_id)? => Naming::AsWritten,
            naming => naming,
        };
        let (placing, postcode, placed_by) = self.placing(order, sought, hit.record_id)?;
        if self.ruled_out(order, sought, hit.record_id, placing, postcode)? {
            return Ok(Keys::UNNAMED);
        }
        Ok(Keys {
            unnamed: false,
            placing,
            contradicted: postcode == Standing::Contradicts,
            other_type: naming == Naming::OtherType,
            postcode,
            naming,
            placed_by,
            renown: None,
            size: u8::MAX,
        })
    }

    pub(super) fn order_by_names(
        &self,
        order: &NameOrder,
        options: &TextSearchOptions,
        hits: &mut Vec<TextSearchHit>,
    ) -> Result<Vec<bool>> {
        let sought = self.sought(order, hits)?;
        let searched = hits.len();
        for hit in &order.found {
            if !hits.iter().any(|held| held.record_id == hit.record_id)
                && self.in_scope(options, hit)?
            {
                let mut hit = hit.clone();
                if hit.placement.is_outside() && !self.placed_elsewhere(order, &hit)? {
                    hit.placement = Placement::Held;
                }
                hits.push(hit);
            }
        }
        for hit in hits.iter_mut() {
            let part = &order.parts[sought];
            if self.part_naming(part, hit.record_id, &hit.record.layer)? < Naming::None {
                hit.matched = self.judged_by_names(order, sought, hit)?;
                if let Some(point) = self.stated_postcode_point(order, sought, hit.record_id)? {
                    street_at(&mut hit.record, point);
                }
            }
        }
        let first = match order.parts.len() {
            1 => {
                let part = &order.parts[sought];
                let mut whole = Vec::with_capacity(searched);
                for hit in &hits[..searched] {
                    let naming = self.part_naming(part, hit.record_id, &hit.record.layer)?;
                    whole.push(naming > Naming::Whole);
                }
                let mut searched_hits = hits.drain(..searched).zip(whole).collect::<Vec<_>>();
                searched_hits.sort_by_key(|(_, rest)| *rest);
                hits.splice(0..0, searched_hits.into_iter().map(|(hit, _)| hit));
                searched
            }
            _ => 0,
        };
        let mut keyed = Vec::with_capacity(hits.len() - first);
        for (at, hit) in hits.drain(first..).enumerate() {
            keyed.push((self.keys(order, sought, &hit)?, at, hit));
        }
        keyed.sort_by_key(|(keys, at, _)| (*keys, *at));
        let locality_in_country = order.parts.len() == 2
            && order.parts[1 - sought].label == Label::Country
            && matches!(
                keyed.as_slice(),
                [(first, _, locality), (second, _, area), ..]
                    if first == second
                        && locality.record.layer == Layer::Locality.as_str()
                        && matches!(
                            Layer::parse(&area.record.layer),
                            Some(Layer::District | Layer::Region)
                        )
            );
        if order.parts.len() > 1 && !locality_in_country {
            let key = &order.parts[sought].key;
            for (keys, _, hit) in &mut keyed {
                if !keys.unnamed {
                    let kind = self.pack.records().place_type(hit.record_id)?;
                    keys.renown = Some(self.queries().renown(hit, key, options.focus)?);
                    keys.size = kind.as_deref().and_then(place_rank).unwrap_or(u8::MAX);
                }
            }
            keyed.sort_by_key(|(keys, at, _)| (*keys, *at));
        }
        if order.parts.len() == 2
            && order.parts[sought].label == Label::Street
            && order.parts[1 - sought].label == Label::Locality
            && keyed
                .first()
                .is_some_and(|(keys, _, _)| keys.placing == Placing::Not)
        {
            let town = &order.parts[1 - sought];
            keyed.sort_by_key(|(_, _, hit)| !town.areas.contains(&hit.record_id));
        }
        let mut unnamed = vec![false; hits.len()];
        for (keys, _, hit) in keyed {
            unnamed.push(keys.unnamed || keys.placing == Placing::Not);
            hits.push(hit);
        }
        Ok(unnamed)
    }

    pub(super) fn place_tier(&self, record: RowIndex) -> Result<Option<PlaceLayer>> {
        Ok(match self.place_table.by_row(record)? {
            Some(id) => self.place_table.entry(id)?.tier,
            None => None,
        })
    }

    fn placed_elsewhere(&self, order: &NameOrder, hit: &TextSearchHit) -> Result<bool> {
        for (at, part) in order.parts.iter().enumerate() {
            if self.part_naming(part, hit.record_id, &hit.record.layer)? < Naming::None {
                return Ok(self.placing(order, at, hit.record_id)?.0 == Placing::Not);
            }
        }
        Ok(false)
    }

    fn judged_by_names(
        &self,
        order: &NameOrder,
        sought: usize,
        hit: &TextSearchHit,
    ) -> Result<QueryMatch> {
        let mut matched = QueryMatch::default();
        let holding = self.areas_holding(hit.record_id)?;
        for (at, part) in order.parts.iter().enumerate() {
            let (how, label) = if at == sought {
                let how = match self.part_naming(part, hit.record_id, &hit.record.layer)? {
                    Naming::AsWritten | Naming::Whole => PartMatch::Matched,
                    Naming::BarType if self.writes_a_name(&part.key, hit)? => PartMatch::Matched,
                    Naming::BarType | Naming::Misspelt | Naming::InPart | Naming::OtherType => {
                        PartMatch::Partial
                    }
                    Naming::None => PartMatch::Unmatched,
                };
                (how, slot_label(&hit.record.layer))
            } else if part.postcode.is_some() {
                let how = Standing::part(self.postcode_places(part, hit.record_id)?.standing);
                (how, Some(Label::Postcode))
            } else if let Some(&area) = holding.iter().find(|area| part.areas.contains(area)) {
                (
                    PartMatch::Matched,
                    slot_label(&self.pack.record_summary(area)?.layer),
                )
            } else {
                let how = if self.placing_by_longer(part, &holding)? {
                    PartMatch::Partial
                } else {
                    PartMatch::Unmatched
                };
                let label = [
                    Layer::Postcode,
                    Layer::Locality,
                    Layer::Region,
                    Layer::Country,
                ]
                .into_iter()
                .find(|layer| part.area_layers.contains(layer))
                .and_then(|layer| slot_label(layer.as_str()));
                (how, label)
            };
            if let Some(slot) = part_of(&mut matched, label.unwrap_or(part.label)) {
                *slot = Some(slot.map_or(how, |held| held.max(how)));
            }
        }
        Ok(matched)
    }
}

fn memo_part<K: Eq + std::hash::Hash, T: Copy>(
    cache: &RefCell<HashMap<K, T>>,
    key: K,
    read: impl FnOnce() -> Result<T>,
) -> Result<T> {
    Ok(match cache.borrow_mut().entry(key) {
        std::collections::hash_map::Entry::Occupied(held) => *held.get(),
        std::collections::hash_map::Entry::Vacant(slot) => *slot.insert(read()?),
    })
}

fn spellings(key: &str) -> Vec<String> {
    let mut spellings = vec![key.to_string()];
    let words = key.split_whitespace().collect::<Vec<_>>();
    if words.len() > 1 && words.iter().all(|word| word.chars().count() == 1) {
        spellings.push(words.concat());
    }
    spellings
}

pub(super) fn is_code_of(
    pack: &pack::Reader,
    dictionaries: &Dictionaries,
    key: &str,
    record: RowIndex,
    layer: &str,
) -> bool {
    if layer == Layer::Country.as_str() {
        return country_code(key).is_some_and(|code| pack.countries_of(code).contains(&record));
    }
    layer == Layer::Region.as_str()
        && lattice::dictionary_key(key).is_some_and(|key| {
            dictionaries
                .regions(&key)
                .into_iter()
                .any(|region| RowIndex::from(region) == record)
        })
}

fn country_code(key: &str) -> Option<CountryCode> {
    if !key.chars().all(|c| c.is_ascii_alphabetic()) {
        return None;
    }
    match key.len() {
        2 => CountryCode::parse(key),
        3 => crate::util::iso::alpha2_of(&key.to_ascii_uppercase()).and_then(CountryCode::parse),
        _ => None,
    }
}

fn coarseness(layer: &str) -> usize {
    [
        Layer::Country,
        Layer::Region,
        Layer::District,
        Layer::Locality,
        Layer::Neighbourhood,
    ]
    .iter()
    .position(|area| area.as_str() == layer)
    .unwrap_or(usize::MAX)
}

fn slot_label(layer: &str) -> Option<Label> {
    [
        (Layer::Street, Label::Street),
        (Layer::Locality, Label::Locality),
        (Layer::Region, Label::Region),
        (Layer::Postcode, Label::Postcode),
        (Layer::Country, Label::Country),
    ]
    .into_iter()
    .find(|(own, _)| own.as_str() == layer)
    .map(|(_, label)| label)
}

const NAMED_WINDOW: usize = 50;

fn is_area(layer: &str) -> bool {
    reach::is_place(layer) || layer == Layer::Postcode.as_str()
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Kind {
    Area,
    Street,
}

impl Kind {
    fn of(layer: &str) -> Option<Self> {
        if is_area(layer) {
            Some(Self::Area)
        } else if layer == Layer::Street.as_str() {
            Some(Self::Street)
        } else {
            None
        }
    }
}

fn removable_street_type(dictionaries: &Dictionaries, word: &str) -> bool {
    dictionaries.is_street_type(word) && !dictionaries.is_direction(word)
}

fn type_free(key: &str, kind: Kind, dictionaries: &Dictionaries) -> Vec<String> {
    let mut free = match kind {
        Kind::Area => lattice::dictionary::admin_aliases(key),
        Kind::Street => {
            let words = key.split_whitespace().collect::<Vec<_>>();
            let mut free = Vec::new();
            if words.len() > 1 {
                for (at, word) in words.iter().enumerate() {
                    if removable_street_type(dictionaries, word) {
                        free.push(
                            words
                                .iter()
                                .enumerate()
                                .filter(|(other, _)| *other != at)
                                .map(|(_, word)| *word)
                                .collect::<Vec<_>>()
                                .join(" "),
                        );
                    }
                }
            }
            free
        }
    };
    free.retain(|free| free != key && !free.is_empty());
    free.sort();
    free.dedup();
    free
}

fn field_words(field: &[(Vec<String>, Label)]) -> Vec<String> {
    field
        .iter()
        .flat_map(|(words, _)| words.iter().cloned())
        .collect()
}

#[cfg(test)]
mod tests {
    use std::{
        path::{Path, PathBuf},
        sync::{LazyLock, OnceLock},
    };

    use crate::{
        builder::{
            addresses::AddressFile,
            osm::{
                BuildOsmOptions,
                areas::pack_tests::build_with_test_areas as build_osm_pack,
                test_pbf::{TestElement, node, relation, way, write_pbf},
            },
        },
        calibration,
        search::{TextSearchOptions, TextSearcher},
        test_support::TempDir,
    };

    const NOTHING: &str = "Zqxjvbr";

    fn elements() -> Vec<Vec<TestElement>> {
        let (mut nodes, mut ways, mut relations) = (Vec::new(), Vec::new(), Vec::new());
        let mut next_node = 1;
        let mut square = |id: i64,
                          [lon0, lat0, lon1, lat1]: [f64; 4],
                          tags: &[(&'static str, &'static str)],
                          nodes: &mut Vec<TestElement>,
                          ways: &mut Vec<TestElement>,
                          relations: &mut Vec<TestElement>| {
            let first = next_node;
            for (lat, lon) in [(lat0, lon0), (lat0, lon1), (lat1, lon1), (lat1, lon0)] {
                nodes.push(node(next_node, lat, lon, &[]));
                next_node += 1;
            }
            ways.push(way(
                id,
                &[first, first + 1, first + 2, first + 3, first],
                &[],
            ));
            let mut tags = tags.to_vec();
            tags.extend([("boundary", "administrative"), ("type", "boundary")]);
            relations.push(relation(id, &[(id, "outer")], &tags));
        };
        let admin =
            |level: &'static str, name: &'static str| vec![("admin_level", level), ("name", name)];
        for (id, bounds, tags) in [
            (1, [0.0, 40.0, 10.0, 50.0], {
                let mut tags = admin("2", "United States");
                tags.push(("ISO3166-1:alpha2", "US"));
                tags
            }),
            (2, [1.0, 41.0, 9.0, 49.0], {
                let mut tags = admin("4", "Rhode Island");
                tags.push(("ISO3166-2", "US-RI"));
                tags
            }),
            (3, [1.0, 41.0, 3.0, 43.0], admin("6", "Bristol County")),
            (4, [3.0, 41.0, 5.0, 43.0], admin("6", "Washington County")),
            (5, [5.0, 41.0, 9.0, 43.0], admin("6", "Providence County")),
            (10, [1.1, 41.1, 1.9, 41.9], admin("8", "Bristol")),
            (11, [3.1, 41.1, 3.9, 41.9], admin("8", "Exeter")),
            (12, [4.1, 41.1, 4.9, 41.9], admin("8", "Hopkinton")),
            (13, [3.1, 42.1, 3.9, 42.9], admin("8", "Wakefield")),
            (14, [5.1, 41.1, 5.9, 41.9], admin("8", "Providence")),
            (15, [6.1, 41.1, 6.9, 41.9], admin("8", "East Providence")),
            (16, [7.1, 41.1, 7.9, 41.9], admin("8", "Cranston")),
            (17, [5.1, 42.1, 5.9, 42.9], {
                let mut tags = admin("8", "Գյումրի");
                tags.push(("name:en", "Gyumri"));
                tags
            }),
            (6, [1.0, 44.0, 3.0, 46.0], {
                let mut tags = admin("6", "Newport County");
                tags.push(("alt_name", "Newport"));
                tags
            }),
            (18, [1.1, 44.1, 1.9, 44.9], admin("8", "Newport")),
            (19, [2.1, 44.1, 2.9, 44.9], admin("8", "Tiverton")),
            (7, [1.0, 46.0, 3.0, 48.0], {
                let mut tags = admin("6", "Lindale County");
                tags.push(("alt_name", "Lindale"));
                tags
            }),
            (20, [1.1, 46.1, 1.9, 46.9], admin("8", "Lindale")),
            (21, [7.1, 46.1, 7.9, 46.9], admin("10", "Lindale")),
            (22, [5.1, 44.1, 5.9, 44.9], admin("8", "West Exeter")),
        ] {
            square(id, bounds, &tags, &mut nodes, &mut ways, &mut relations);
        }
        let mut street = |id: i64, name: &'static str, lon: f64, lat: f64| {
            let first = next_node;
            nodes.push(node(first, lat, lon, &[]));
            nodes.push(node(first + 1, lat, lon + 0.1, &[]));
            next_node += 2;
            ways.push(way(
                id,
                &[first, first + 1],
                &[("highway", "residential"), ("name", name)],
            ));
        };
        street(100, "Hope Street", 1.4, 41.5);
        street(101, "Exeter Road", 4.4, 41.5);
        street(102, "Merkholtz", 4.4, 41.6);
        street(103, "Town Wharf", 4.4, 41.7);
        street(104, "Mooresfield Road", 3.4, 42.5);
        street(105, "Main Street", 5.4, 41.5);
        street(106, "Main Street", 6.4, 41.5);
        street(107, "Cranston Street", 7.4, 41.5);
        street(108, "Cranston Street", 5.4, 41.6);
        street(109, "Providence Cranston Road", 3.4, 41.3);
        street(110, "Abovyan Street", 5.4, 42.5);
        street(111, "Quonset Point Road", 1.4, 41.8);
        street(112, "USA Avenue", 5.4, 41.8);
        street(113, "Providence Street", 7.4, 41.8);
        street(114, "Rue de la Grande Vingtaine", 1.4, 41.9);
        street(115, "Spring Street", 2.4, 44.5);
        street(116, "Hope Road", 3.4, 42.6);
        street(117, "Oak Street", 2.5, 41.5);
        street(121, "Pine Road", 1.4, 46.5);
        street(122, "Pine Station Road", 7.4, 46.5);
        street(123, "Oak Road", 1.7, 41.703);
        street(124, "Cedar Street", 1.4, 41.4);
        street(125, "Birch Road", 1.7, 41.75);
        street(126, "Elmgrove Drive", 5.4, 44.5);
        street(127, "Elmgrove Road", 1.4, 41.5);
        street(128, "Harbour Lane", 5.4, 44.6);
        street(129, "Harbour Street", 1.4, 41.6);
        let mut primary = |id: i64, name: &'static str, lon: f64, lat: f64| {
            let first = next_node;
            nodes.push(node(first, lat, lon, &[]));
            nodes.push(node(first + 1, lat, lon + 0.05, &[]));
            next_node += 2;
            ways.push(way(
                id,
                &[first, first + 1],
                &[("highway", "primary"), ("name", name)],
            ));
        };
        primary(250, "Elm Street", 1.6, 41.3);
        primary(119, "Spring Street", 1.4, 44.5);
        primary(120, "Oak Street", 1.7, 41.7);
        primary(126, "Birch Street", 1.7, 41.753);
        for at in 0..super::NAMED_WINDOW {
            let (column, row) = (at % 10, at / 10);
            primary(
                200 + at as i64,
                "Elm Street",
                2.05 + column as f64 * 0.09,
                42.1 + row as f64 * 0.15,
            );
        }
        for (at, number) in ["1", "2", "3", "4", "5"].into_iter().enumerate() {
            nodes.push(node(
                800 + at as i64,
                41.5001,
                1.41 + at as f64 * 0.01,
                &[
                    ("addr:housenumber", number),
                    ("addr:street", "Hope Street"),
                    ("addr:postcode", "02809"),
                    ("addr:city", "Bristol"),
                ],
            ));
        }
        for (at, number) in ["1", "2", "3"].into_iter().enumerate() {
            nodes.push(node(
                850 + at as i64,
                41.7001,
                1.71 + at as f64 * 0.01,
                &[
                    ("addr:housenumber", number),
                    ("addr:street", "Oak Street"),
                    ("addr:postcode", "02809"),
                    ("addr:city", "Bristol"),
                ],
            ));
        }
        nodes.push(node(
            900,
            41.5,
            3.5,
            &[("place", "village"), ("name", "Merkholtz")],
        ));
        nodes.push(node(
            901,
            41.5,
            20.0,
            &[("place", "village"), ("name", "Quonset")],
        ));
        nodes.push(node(
            902,
            41.3,
            1.3,
            &[("place", "hamlet"), ("name", "Cà Baldino")],
        ));
        nodes.push(node(
            903,
            41.3,
            1.6,
            &[("place", "hamlet"), ("name", "Ca' Baldino")],
        ));
        nodes.push(node(
            904,
            41.85,
            1.5,
            &[
                ("place", "village"),
                ("name", "La Vingtaine de St. Nicolas"),
            ],
        ));
        nodes.push(node(
            905,
            41.86,
            1.5,
            &[("place", "village"), ("name", "Old Mill, Plainfield")],
        ));
        nodes.push(node(
            906,
            41.87,
            1.5,
            &[("place", "village"), ("name", "Plainfield")],
        ));
        nodes.push(node(
            910,
            47.8,
            2.8,
            &[("place", "town"), ("name", "Lindale")],
        ));
        for at in 0..super::NAMED_WINDOW {
            nodes.push(node(
                1000 + at as i64,
                41.8001,
                1.6 + at as f64 * 0.002,
                &[
                    ("addr:housenumber", String::leak((at + 1).to_string())),
                    ("addr:street", "Cedar Street"),
                    ("addr:postcode", String::leak(format!("029{at:02}"))),
                ],
            ));
        }
        for (at, number) in ["1", "2"].into_iter().enumerate() {
            nodes.push(node(
                1050 + at as i64,
                41.4001,
                1.401 + at as f64 * 0.001,
                &[
                    ("addr:housenumber", number),
                    ("addr:street", "Cedar Street"),
                    ("addr:postcode", "02885"),
                ],
            ));
        }
        nodes.push(node(
            1052,
            41.4001,
            1.404,
            &[
                ("addr:housenumber", "3"),
                ("addr:street", "Cedar Street"),
                ("addr:postcode", "02886"),
            ],
        ));
        for (at, (street, lat, postcode)) in [
            ("Birch Road", 41.7501, "02831"),
            ("Birch Street", 41.7531, "02830"),
        ]
        .into_iter()
        .enumerate()
        {
            nodes.push(node(
                1053 + at as i64,
                lat,
                1.71,
                &[
                    ("addr:housenumber", "1"),
                    ("addr:street", street),
                    ("addr:postcode", postcode),
                ],
            ));
        }
        vec![nodes, ways, relations]
    }

    static FIXTURE: LazyLock<TempDir> = LazyLock::new(|| {
        let dir = TempDir::new("names");
        let input = dir.join("fixture.osm.pbf");
        write_pbf(&input, &elements());
        let options = BuildOsmOptions {
            inputs: vec![input],
            pack: dir.join("pack"),
            ..BuildOsmOptions::default()
        };
        build_osm_pack(&options).expect("build");
        dir
    });

    fn fixture() -> PathBuf {
        FIXTURE.join("pack")
    }

    fn searcher() -> &'static TextSearcher {
        static SEARCHER: OnceLock<TextSearcher> = OnceLock::new();
        SEARCHER.get_or_init(|| TextSearcher::open(fixture()).expect("searcher"))
    }

    fn ask(searcher: &TextSearcher, query: &str) -> Vec<super::TextSearchHit> {
        searcher
            .search(&TextSearchOptions::new(query, 5))
            .expect("search")
    }

    fn first(searcher: &TextSearcher, query: &str) -> Option<String> {
        ask(searcher, query)
            .into_iter()
            .next()
            .map(|hit| hit.record.id)
    }

    fn answers(query: &str, expected: &str) {
        assert_eq!(
            first(searcher(), query).as_deref(),
            Some(expected),
            "{query}"
        );
    }

    #[test]
    fn a_town_its_state_holds_comes_before_a_road_named_bar_its_type() {
        answers("Exeter, RI", "osm:relation:11");
    }

    #[test]
    fn a_unit_or_street_type_alone_cannot_name_a_place_ahead_of_the_stated_town() {
        use crate::search::test_corpus::tagged;
        let searcher = searcher();
        for (head, reading) in [
            ("unit 0001", "unit/unit 0001/postcode"),
            ("apt 24", "apt/unit 24/house_number"),
            ("suite b", "suite/unit b/unit"),
            ("st", "st/other"),
            ("road", "road/other"),
            ("drive", "drive/other"),
            ("main", "main/street"),
        ] {
            for town in ["exeter", "bristol"] {
                let text = format!("{head}, {town}, RI");
                let pieces = tagged(&format!("{reading} {town}/locality ri/region"));
                let order = searcher
                    .name_order(
                        &text,
                        &pieces,
                        &super::Filters::default(),
                        None,
                        &super::Request::new(super::Budget::DEFAULT),
                    )
                    .expect("name order");
                assert_eq!(order.is_some(), head == "main", "{text}");
                let text = format!("{head}, {town}");
                let pieces = tagged(&format!("{reading} {town}/locality"));
                let order = searcher
                    .name_order(
                        &text,
                        &pieces,
                        &super::Filters::default(),
                        None,
                        &super::Request::new(super::Budget::DEFAULT),
                    )
                    .expect("name order");
                assert!(order.is_some(), "{text}");
            }
        }
    }

    #[test]
    fn a_part_that_names_nothing_is_left_out() {
        answers(&format!("Exeter, {NOTHING}, RI"), "osm:relation:11");
    }

    #[test]
    fn the_county_and_the_state_both_hold_the_town() {
        answers("Bristol, Bristol County, RI", "osm:relation:10");
    }

    #[test]
    fn a_whole_name_comes_before_one_named_with_a_type_word_added() {
        answers("Bristol County, RI", "osm:relation:3");
        answers("Bristol, RI", "osm:relation:10");
    }

    #[test]
    fn the_state_is_where_though_written_first() {
        answers("RI, Cranston", "osm:relation:16");
    }

    #[test]
    fn the_postcode_is_the_finest_thing_named() {
        answers("Bristol, RI 02809", "derived:osm:postcode:us:02809");
    }

    #[test]
    fn a_town_holding_the_street_makes_the_street_sought() {
        answers("Cranston Street, Cranston", "osm:way:107");
        answers("Cranston Street, Providence", "osm:way:108");
    }

    #[test]
    fn a_road_is_named_bar_its_type_and_misspelt() {
        answers("Mooresfield, Wakefield", "osm:way:104");
        answers("Mooresfeild Road, Wakefield", "osm:way:104");
    }

    #[test]
    fn a_type_word_may_come_before_or_after_the_name() {
        answers("Town of Bristol, RI", "osm:relation:10");
        answers("Bristol town, RI", "osm:relation:10");
    }

    #[test]
    fn a_name_with_its_state_answers_as_the_name_alone() {
        let bare = first(searcher(), "Merkholtz");
        assert!(bare.is_some());
        assert_eq!(first(searcher(), "Merkholtz, RI"), bare);
    }

    #[test]
    fn records_every_key_leaves_equal_stand_by_nearness_fame_own_name_and_size() {
        use crate::record::{ObjectType, PlaceLayer, Record, SourceProvenance};
        use crate::search::test_corpus::{
            chain, corpus, extend_context_names, place_record, tagged,
        };

        let best_first = [
            ("city", 60, false),
            ("town", 46, false),
            ("town", 50, true),
            ("town", 20, false),
            ("village", 20, false),
            ("hamlet", 0, false),
        ];
        let named = [
            ("Neustadt", "Bayern"),
            ("Bergen", "Limburg"),
            ("Orléans", "Québec"),
            ("Ивановка", "Татарстан"),
            ("Ναύπακτος", "Κρήτη"),
        ];
        let at = |rank: usize| [10.0 + rank as f64, 45.0];
        let dir = corpus("records-equal-by-every-key", |writer| {
            let relation = |id| SourceProvenance::osm(ObjectType::Relation, id);
            let mut areas = Vec::new();
            for (turn, (name, area)) in named.into_iter().enumerate() {
                let mut settle = |layer, record, context| {
                    writer
                        .add(&Record::Place(layer, record), context)
                        .expect("place")
                };
                let first_id = 10 * (turn as i64 + 1);
                let held = settle(
                    PlaceLayer::Region,
                    place_record(area, "admin_level:4", at(0), relation(turn as i64 + 1)),
                    None,
                );
                areas.push((held, area));
                let mut written = best_first.iter().enumerate().collect::<Vec<_>>();
                written.rotate_left(turn + 1);
                for (rank, &(kind, importance, by_other_name)) in written {
                    let id = relation(first_id + rank as i64);
                    let mut record = place_record(name, kind, at(rank), id);
                    record.prominence.importance = importance;
                    if by_other_name {
                        record.alt_names = vec![record.name];
                        record.name = "Qwyzdrul".to_string();
                    }
                    settle(
                        PlaceLayer::Locality,
                        record,
                        chain(&[(PlaceLayer::Region, held)]),
                    );
                }
            }
            extend_context_names(writer, &mut Default::default(), areas);
        });
        let searcher = TextSearcher::open(&dir).expect("searcher");
        for (turn, (name, area)) in named.into_iter().enumerate() {
            let query = format!("{name}, {area}");
            let pieces = tagged(&format!(
                "{}/locality {}/region",
                name.to_lowercase(),
                area.to_lowercase()
            ));
            let ids = (0..best_first.len())
                .map(|rank| format!("osm:relation:{}", 10 * (turn + 1) + rank))
                .collect::<Vec<_>>();
            let ordered = |focus| {
                let request = super::Request::new(super::Budget::DEFAULT);
                let order = searcher
                    .name_order(&query, &pieces, &super::Filters::default(), focus, &request)
                    .expect("order")
                    .expect("names");
                let options = TextSearchOptions {
                    focus,
                    ..TextSearchOptions::new(&query, 10)
                };
                let mut hits = order.found.iter().rev().cloned().collect::<Vec<_>>();
                searcher
                    .order_by_names(&order, &options, &mut hits)
                    .expect("ordered");
                hits.into_iter()
                    .map(|hit| hit.record.id)
                    .filter(|id| ids.contains(id))
                    .collect::<Vec<_>>()
            };
            assert_eq!(ordered(None), ids, "{query}");
            for (rank, id) in ids.iter().enumerate() {
                assert_eq!(ordered(Some(at(rank))).first(), Some(id), "{query} {rank}");
            }
        }
    }

    #[test]
    fn a_partial_town_and_another_street_type_do_not_displace_the_stated_town() {
        for (wanted, other, id) in [
            ("Elmgrove Road", "Elmgrove Drive", "osm:way:126"),
            ("Harbour Street", "Harbour Lane", "osm:way:128"),
        ] {
            for gap in [", ", " "] {
                let q = format!("{wanted}{gap}Exeter");
                for limit in [1, 3, 5, 10] {
                    let hits = searcher()
                        .search(&TextSearchOptions::new(&q, limit))
                        .expect("search");
                    assert_eq!(
                        hits[0].record.id, "osm:relation:11",
                        "{q} {limit} {:?}",
                        hits[0].record.label
                    );
                    assert!(hits[0].fallback, "{q} {limit}");
                }
                answers(&format!("{other}{gap}West Exeter"), id);
            }
        }
    }

    #[test]
    fn the_street_in_the_town_named_comes_before_one_in_a_longer_name() {
        answers("Main Street, Providence", "osm:way:105");
        answers("Main Street, East Providence", "osm:way:106");
    }

    #[test]
    fn a_town_in_a_second_script_answers_to_either_name() {
        answers("Gyumri, RI", "osm:relation:17");
        answers("Գյումրի, RI", "osm:relation:17");
    }

    #[test]
    fn the_same_row_as_a_street_and_as_an_estimate_keeps_its_own_name_fit() {
        use crate::search::test_corpus::{corpus, street_record, tagged};
        let dir = corpus("estimated-name", |writer| {
            writer
                .add(&street_record("osm:way:1", "Elmton Street").into(), None)
                .expect("street");
        });
        let searcher = TextSearcher::open(&dir).expect("searcher");
        let request = super::Request::new(super::Budget::DEFAULT);
        let order = searcher
            .name_order(
                "Elmton",
                &tagged("elmton/street"),
                &super::Filters::default(),
                None,
                &request,
            )
            .expect("order")
            .expect("names");
        let part = &order.parts[0];
        let street = super::Layer::Street.as_str();
        let estimate = super::Layer::Interpolation.as_str();
        let expected = searcher.naming(&part.key, 0, estimate).expect("estimate");
        assert_ne!(
            searcher.part_naming(part, 0, street).expect("street"),
            expected
        );
        assert_eq!(
            searcher.part_naming(part, 0, estimate).expect("estimate"),
            expected
        );
    }

    #[test]
    fn placing_a_candidate_does_not_reread_the_layers_of_all_namesakes() {
        use crate::record::{ObjectType, PlaceLayer};
        use crate::search::test_corpus::{corpus, place, tagged};

        let dir = corpus("many-town-namesakes", |writer| {
            for id in 1..=128 {
                place(
                    writer,
                    PlaceLayer::Locality,
                    "Northwood",
                    ObjectType::Node,
                    id,
                    [id as f64, 40.0],
                    None,
                );
            }
            place(
                writer,
                PlaceLayer::Locality,
                "Elmton",
                ObjectType::Node,
                129,
                [0.0, 40.0],
                None,
            );
        });
        let searcher = TextSearcher::open(&dir).expect("searcher");
        let request = super::Request::new(super::Budget::DEFAULT);
        let order = searcher
            .name_order(
                "Elmton, Northwood",
                &tagged("elmton/locality northwood/locality"),
                &super::Filters::default(),
                None,
                &request,
            )
            .expect("order")
            .expect("names");
        assert_eq!(order.parts[1].areas.len(), 128);
        let before = request.read();
        let placed = searcher
            .placing(&order, 0, order.parts[0].named[0])
            .expect("placement");
        assert_eq!(placed.0, super::Placing::Not);
        let read = request.read() - before;
        assert!(read < 8, "one candidate required {read} record blocks");
        let part = &order.parts[0];
        let holding = &order.parts[1].named;
        assert!(!searcher.placing_by_longer(part, holding).expect("first"));
        let before = request.read();
        assert!(!searcher.placing_by_longer(part, holding).expect("second"));
        assert_eq!(request.read(), before);
        let before = request.read();
        let first = searcher.sought(&order, &[]).expect("sought");
        let initial = request.read() - before;
        let before = request.read();
        assert_eq!(searcher.sought(&order, &[]).expect("sought"), first);
        let repeated = request.read() - before;
        assert!(
            repeated < initial,
            "{initial} blocks initially, {repeated} when repeated"
        );
    }

    #[test]
    fn a_street_in_the_stated_town_and_postcode_comes_first_in_any_order() {
        for query in [
            "Elm Street, Bristol, 02809",
            "Elm Street Bristol 02809",
            "Bristol, Elm Street, 02809",
            "02809, Bristol, Elm Street",
            "Elm Street, Bristol",
            "Elm Street Bristol",
            "Bristol, Elm Street",
        ] {
            answers(query, "osm:way:250");
        }
    }

    #[test]
    fn postcode_evidence_for_a_street_is_read_once_per_part() {
        let searcher = searcher();
        let request = super::Request::new(super::Budget::DEFAULT);
        let order = searcher
            .name_order(
                "Elm Street, 02809",
                &crate::search::test_corpus::tagged("elm/street street/street 02809/postcode"),
                &super::Filters::default(),
                None,
                &request,
            )
            .expect("order")
            .expect("parts");
        let part = order
            .parts
            .iter()
            .find(|p| p.postcode.is_some())
            .expect("postal part");
        let record = order
            .found
            .iter()
            .find(|h| h.record.layer == super::Layer::Street.as_str())
            .expect("street")
            .record_id;
        let first = searcher.postcode_places(part, record).expect("evidence");
        let before = request.read();
        for _ in 0..4 {
            let again = searcher.postcode_places(part, record).expect("again");
            assert_eq!((first.standing, first.point), (again.standing, again.point));
        }
        assert_eq!(request.read(), before);
    }

    #[test]
    fn a_postcode_its_numbers_state_places_their_street() {
        answers("Oak Street 02809", "osm:way:120");
        answers("Oak Street, 02809", "osm:way:120");
    }

    #[test]
    fn a_street_of_another_type_in_the_stated_town_comes_before_one_elsewhere() {
        answers("Hope Road, Bristol", "osm:way:100");
        answers("Hope Road", "osm:way:116");
    }

    #[test]
    fn a_street_the_town_holds_comes_before_one_its_namesake_county_holds() {
        answers("Spring Street, Newport", "osm:way:119");
        answers("Spring Street, Tiverton", "osm:way:115");
    }

    #[test]
    fn a_namesake_holding_no_answer_or_lying_elsewhere_never_puts_a_street_behind() {
        answers("Pine Road, Lindale", "osm:way:121");
    }

    #[test]
    fn a_street_named_as_written_comes_before_another_road_type_its_numbers_place() {
        answers("Oak Road 02809", "osm:way:123");
    }

    #[test]
    fn a_street_whose_numbers_state_another_postcode_comes_after_one_of_another_type_whose_numbers_state_it()
     {
        answers("Birch Road 02830", "osm:way:126");
    }

    #[test]
    fn a_street_inside_the_postcode_its_numbers_state_keeps_its_own_point() {
        let hits = ask(searcher(), "Hope Street 02809");
        let first = hits.first().expect("an answer");
        assert_eq!(first.record.id, "osm:way:100");
        assert_eq!(first.matched.postcode, Some(super::PartMatch::Matched));
        let point = first.record.point.expect("a point");
        assert!((point.lat - 41.5).abs() < 1e-6, "{point:?}");
    }

    fn cedar_street_in_02885() -> Vec<super::TextSearchHit> {
        searcher()
            .search(&TextSearchOptions {
                query: "Cedar Street 02885".to_string(),
                limit: 5,
                layer: None,
                countries: Vec::new(),
                focus: Some([1.65, 41.8]),
                bbox: None,
            })
            .expect("search")
    }

    #[test]
    fn a_street_answers_though_its_numbers_elsewhere_fill_the_name_lookup() {
        let hits = cedar_street_in_02885();
        let first = hits.first().expect("an answer");
        assert_eq!(first.record.id, "osm:way:124");
        assert_eq!(first.matched.postcode, Some(super::PartMatch::Matched));
    }

    #[test]
    fn a_street_outside_the_postcode_answers_at_its_numbers_stating_it() {
        let hits = cedar_street_in_02885();
        let point = hits
            .first()
            .and_then(|hit| hit.record.point)
            .expect("a point");
        assert!((point.lon - 1.4015).abs() < 1e-6, "{point:?}");
    }

    #[test]
    fn a_town_its_county_holds_comes_before_a_street_its_namesake_city_holds() {
        answers("Cranston, Providence", "osm:relation:16");
    }

    #[test]
    fn a_part_named_only_in_part_never_makes_another_where() {
        answers("Hopkinton, Wharf", "osm:relation:12");
    }

    #[test]
    fn a_comma_in_a_locality_name_stays_inside_it() {
        answers("Old Mill, Plainfield, US", "osm:node:905");
        answers("Plainfield, US", "osm:node:906");
    }

    #[test]
    fn a_field_naming_something_whole_is_one_name() {
        answers("Providence County, RI", "osm:relation:5");
    }

    #[test]
    fn a_country_answers_to_its_codes_and_initials() {
        for query in ["US", "U.S.A."] {
            answers(query, "osm:relation:1");
        }
        let hits = ask(searcher(), "USA");
        assert_eq!(hits[0].record.id, "osm:way:112");
        let country = hits
            .iter()
            .find(|hit| hit.record.id == "osm:relation:1")
            .expect("the country");
        assert_eq!(
            country.matched.country,
            Some(crate::feature_properties::PartMatch::Matched)
        );
        answers("Exeter, R.I.", "osm:relation:11");
        answers("Exeter, R I", "osm:relation:11");
        answers("Exeter, U.S.A.", "osm:relation:11");
        answers("Exeter, RI, USA", "osm:relation:11");
    }

    #[test]
    fn a_bare_name_keeps_the_order_the_search_gives() {
        let ids = |query: &str| {
            ask(searcher(), query)
                .into_iter()
                .map(|hit| hit.record.id)
                .collect::<Vec<_>>()
        };
        let bare = ids("Providence");
        let at = |id: &str| {
            bare.iter()
                .position(|held| held == id)
                .unwrap_or(usize::MAX)
        };
        assert_eq!(bare[0], "osm:relation:14", "{bare:?}");
        answers("La Vingtaine de St. Nicolas", "osm:node:904");
        assert!(at("osm:relation:15") < at("osm:way:113"), "{bare:?}");
    }

    #[test]
    fn a_name_written_as_asked_comes_before_one_alike_once_folded() {
        answers("Cà Baldino", "osm:node:902");
        answers("Ca' Baldino", "osm:node:903");
        answers("Cà Baldino, RI", "osm:node:902");
        let one = searcher()
            .search(&TextSearchOptions::new("Cà Baldino", 1))
            .expect("search");
        assert_eq!(one[0].record.id, "osm:node:902");
    }

    #[test]
    fn a_place_in_no_area_is_neither_in_nor_out_of_the_state() {
        answers("Quonset, RI", "osm:node:901");
    }

    #[test]
    fn each_part_is_judged_by_what_it_names() {
        use crate::feature_properties::PartMatch;
        let matched = |query: &str| ask(searcher(), query).remove(0).matched;
        let usa = matched("Exeter, USA");
        assert_eq!(usa.locality, Some(PartMatch::Matched));
        assert_eq!(usa.country, Some(PartMatch::Matched));
        assert_eq!(usa.region, None);
        let initials = matched("Exeter, R.I.");
        assert_eq!(initials.region, Some(PartMatch::Matched));
        assert_eq!(initials.unit, None);
        assert_eq!(
            matched("Town of Bristol, RI").locality,
            Some(PartMatch::Matched)
        );
        let county = ask(searcher(), "Providence")
            .into_iter()
            .find(|hit| hit.record.id == "osm:relation:5")
            .expect("the county");
        assert_ne!(county.matched.locality, Some(PartMatch::Matched));
        let hits = ask(searcher(), "Hope Street, Exeter");
        let at = |id: &str| hits.iter().position(|hit| hit.record.id == id);
        let elsewhere = at("osm:way:100").expect("the street elsewhere");
        assert_eq!(
            (
                hits[elsewhere].matched.street,
                hits[elsewhere].matched.locality,
                hits[elsewhere].fallback
            ),
            (Some(PartMatch::Matched), Some(PartMatch::Unmatched), true)
        );
        assert!(at("osm:relation:11").is_some_and(|town| town < elsewhere));
    }

    fn areas_and_streets(searcher: &TextSearcher) -> Vec<(u64, String, String)> {
        let pack = &searcher.pack;
        (0..pack.records().record_count())
            .filter_map(|record| {
                let summary = pack.record_summary(record).expect("summary");
                (super::is_area(&summary.layer) || summary.layer == "street").then_some((
                    record,
                    summary.id,
                    summary.name,
                ))
            })
            .collect()
    }

    fn sweep<T: Sync>(cases: &[T], check: impl Fn(&T) -> Option<String> + Sync) -> Vec<String> {
        let threads = std::thread::available_parallelism().map_or(4, usize::from);
        std::thread::scope(|scope| {
            cases
                .chunks(cases.len().div_ceil(threads).max(1))
                .map(|chunk| scope.spawn(|| chunk.iter().filter_map(&check).collect::<Vec<_>>()))
                .collect::<Vec<_>>()
                .into_iter()
                .flat_map(|handle| handle.join().expect("thread"))
                .collect()
        })
    }

    fn names_a_finer_area_elsewhere(
        searcher: &TextSearcher,
        area_name: &str,
        area: u64,
        holding: &[u64],
    ) -> bool {
        let coarseness = |record: u64| {
            super::coarseness(&searcher.pack.record_summary(record).expect("area").layer)
        };
        areas_and_streets(searcher).iter().any(|(other, _, _)| {
            !holding.contains(other)
                && super::is_area(&searcher.pack.record_summary(*other).expect("area").layer)
                && coarseness(*other) > coarseness(area)
                && searcher
                    .pack
                    .records()
                    .names(*other)
                    .expect("names")
                    .iter()
                    .any(|name| name == area_name)
        })
    }

    #[test]
    fn where_a_record_lies_and_a_part_naming_nothing_never_change_the_answer() {
        let searcher = searcher();
        let mut cases = Vec::new();
        for (record, id, name) in areas_and_streets(searcher) {
            if record_layer(searcher, &id) == "postcode" {
                continue;
            }
            if first(searcher, &name).as_deref() != Some(id.as_str()) {
                continue;
            }
            let mut queries = vec![name.clone()];
            let holding = searcher.areas_holding(record).expect("areas");
            for &area in &holding {
                for area_name in searcher.pack.records().names(area).expect("names") {
                    if names_a_finer_area_elsewhere(searcher, &area_name, area, &holding) {
                        continue;
                    }
                    queries.push(format!("{name}, {area_name}"));
                    queries.push(format!("{area_name}, {name}"));
                }
            }
            for query in queries {
                cases.push((format!("{query}, {NOTHING}"), id.clone()));
                cases.push((query, id.clone()));
            }
        }
        assert!(cases.len() > 50, "{} queries", cases.len());
        let wrong = sweep(&cases, |(query, id)| {
            let answer = first(searcher, query);
            (answer.as_deref() != Some(id.as_str()))
                .then(|| format!("{query:?} answers {answer:?}, not {id}"))
        });
        assert!(wrong.is_empty(), "{}", wrong.join("\n"));
    }

    #[test]
    fn a_street_with_its_town_keeps_its_answer_with_the_areas_holding_the_town() {
        let searcher = searcher();
        let streets = areas_and_streets(searcher)
            .into_iter()
            .filter(|(_, id, _)| record_layer(searcher, id) == "street")
            .collect::<Vec<_>>();
        let wrong = sweep(&streets, |(record, id, name)| {
            let holding = searcher.areas_holding(*record).expect("areas");
            let town = holding.iter().find(|area| {
                searcher.pack.record_summary(**area).expect("town").layer == "locality"
            })?;
            let town_name = searcher.pack.record_summary(*town).expect("town").name;
            let with_town = format!("{name}, {town_name}");
            if first(searcher, &with_town).as_deref() != Some(id.as_str()) {
                return Some(format!("{with_town:?} does not answer {id}"));
            }
            let wrong = searcher
                .areas_holding(*town)
                .expect("areas")
                .into_iter()
                .filter_map(|area| {
                    let area_name = searcher.pack.record_summary(area).expect("area").name;
                    let query = format!("{with_town}, {area_name}");
                    (first(searcher, &query).as_deref() != Some(id.as_str()))
                        .then(|| format!("{query:?} does not answer {id}"))
                })
                .collect::<Vec<_>>();
            (!wrong.is_empty()).then(|| wrong.join("\n"))
        });
        assert!(wrong.is_empty(), "{}", wrong.join("\n"));
    }

    fn record_layer(searcher: &TextSearcher, id: &str) -> String {
        let pack = &searcher.pack;
        (0..pack.records().record_count())
            .map(|record| pack.record_summary(record).expect("summary"))
            .find(|summary| summary.id == id)
            .unwrap_or_else(|| panic!("no record {id}"))
            .layer
    }

    fn rows(dir: &Path) -> PathBuf {
        let path = dir.join("rows.geojson");
        let rows = [
            ("1", "Hope Street", "02809", 1.41, 41.5001),
            ("2", "Hope Street", "02809", 1.42, 41.5001),
            ("3", "Hope Street", "02809", 1.43, 41.5001),
            ("4", "Hope Street", "02809", 1.44, 41.5001),
            ("5", "Hope Street", "02809", 1.45, 41.5001),
            ("1", "Cedar Street", "02900", 1.600, 41.8001),
            ("2", "Cedar Street", "02901", 1.602, 41.8001),
            ("3", "Cedar Street", "02902", 1.604, 41.8001),
            ("1", "Cedar Street", "02885", 1.401, 41.4001),
            ("2", "Cedar Street", "02885", 1.402, 41.4001),
            ("3", "Cedar Street", "02886", 1.404, 41.4001),
        ]
        .into_iter()
        .map(|(number, street, postcode, lon, lat)| {
            serde_json::json!({
                "type": "Feature",
                "properties": {"number": number, "street": street,
                               "city": "Bristol", "postcode": postcode},
                "geometry": {"type": "Point", "coordinates": [lon, lat]},
            })
            .to_string()
        })
        .collect::<Vec<_>>()
        .join("\n");
        std::fs::write(&path, rows).expect("rows");
        path
    }

    fn copy_dir(from: &Path, to: &Path) {
        std::fs::create_dir_all(to).expect("dir");
        for entry in std::fs::read_dir(from).expect("read dir") {
            let entry = entry.expect("entry");
            let target = to.join(entry.file_name());
            if entry.file_type().expect("type").is_dir() {
                copy_dir(&entry.path(), &target);
            } else {
                std::fs::copy(entry.path(), target).expect("copy");
            }
        }
    }

    static CALIBRATED: LazyLock<TempDir> = LazyLock::new(|| {
        let dir = TempDir::new("names-cal");
        let pack = dir.join("pack");
        copy_dir(&fixture(), &pack);
        calibration::run(&calibration::Options {
            pack,
            files: vec![AddressFile {
                dataset: "rows".to_string(),
                path: rows(&dir),
                entry: None,
                area: None,
                excluded: Vec::new(),
                outlines: Vec::new(),
                meta: None,
            }],
            rows: 11,
            variants: 3,
            seed: 1,
            radius_m: 100.0,
        })
        .expect("calibrate");
        dir
    });

    fn calibrated() -> &'static TextSearcher {
        static SEARCHER: OnceLock<TextSearcher> = OnceLock::new();
        SEARCHER.get_or_init(|| {
            let searcher = TextSearcher::open(CALIBRATED.join("pack")).expect("searcher");
            assert!(searcher.confidence_model().is_some(), "calibrated");
            searcher
        })
    }

    #[test]
    fn calibration_never_changes_an_answer_to_a_query_with_no_number() {
        let (plain, calibrated) = (searcher(), calibrated());
        let mut queries = Vec::new();
        for (_, id, name) in areas_and_streets(plain) {
            if record_layer(plain, &id) == "postcode" {
                continue;
            }
            queries.extend([
                name.clone(),
                format!("{name}, RI"),
                format!("{name} RI"),
                format!("{name}, USA"),
            ]);
        }
        let ids = |hits: &[super::TextSearchHit]| {
            hits.iter()
                .map(|hit| hit.record.id.clone())
                .collect::<Vec<_>>()
        };
        let wrong = sweep(&queries, |query| {
            let rated = ask(calibrated, query);
            let (plain_ids, rated_ids) = (ids(&ask(plain, query)), ids(&rated));
            if plain_ids != rated_ids {
                Some(format!("{query:?} {plain_ids:?} != {rated_ids:?}"))
            } else if rated
                .iter()
                .any(|hit| hit.confidence != hit.fallback.then_some(0.0))
            {
                Some(format!(
                    "{query:?} carries a confidence beyond the 0 of a fallback"
                ))
            } else {
                None
            }
        });
        assert!(wrong.is_empty(), "{}", wrong.join("\n"));
    }

    #[test]
    fn every_answer_to_a_numbered_query_carries_a_confidence() {
        let calibrated = calibrated();
        for query in [
            "1 Hope Street, Bristol",
            "3 Hope St",
            "2 Hope Street, Bristol, RI 02809",
            "9 Hope Street, Bristol",
            "7 Main Street, Providence",
        ] {
            let hits = ask(calibrated, query);
            assert!(!hits.is_empty(), "{query}");
            assert!(
                hits.iter().all(|hit| hit.confidence.is_some()),
                "{query}: {:?}",
                hits.iter()
                    .map(|hit| (&hit.record.id, hit.confidence))
                    .collect::<Vec<_>>()
            );
        }
        let postcode = ask(calibrated, "02809, Bristol");
        assert_eq!(
            postcode.first().map(|hit| hit.record.id.as_str()),
            Some("derived:osm:postcode:us:02809")
        );
        assert!(postcode.iter().all(|hit| hit.confidence.is_none()));
    }
}
