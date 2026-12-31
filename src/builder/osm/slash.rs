use crate::{
    builder::report::SlashNumberCounts, error::Result, record::AddressComponents,
    util::geo::haversine_m,
};

use super::spill::{AddressBookRow, PendingAddress};

const NEIGHBOUR_RADIUS_M: f64 = 250.0;
const NEIGHBOURS: usize = 8;
const OFF_STREET_GAP: u32 = 10;
const OFF_STREET_RATIO: u32 = 3;
const STREET_VOTES: usize = 2;
const CELL_VOTES: usize = 5;
const AGREEMENT: f64 = 0.8;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Reading {
    UnitFirst,
    NumberFirst,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Fit {
    Clear(Reading),
    Both,
    Alone,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Slash<'a> {
    left: u32,
    right: u32,
    unit: &'a str,
    number: &'a str,
}

fn parse_slash(number: &str) -> Option<Slash<'_>> {
    let (unit, rest) = number.split_once('/')?;
    let (unit, rest) = (unit.trim(), rest.trim());
    Some(Slash {
        left: leading_number(unit)?,
        right: leading_number(rest)?,
        unit,
        number: rest,
    })
}

fn leading_number(value: &str) -> Option<u32> {
    let digits = value
        .find(|character: char| !character.is_ascii_digit())
        .unwrap_or(value.len());
    let suffix = &value[digits..];
    if digits == 0 || suffix.chars().count() > 1 || suffix.chars().any(|c| !c.is_alphabetic()) {
        return None;
    }
    value[..digits].parse().ok()
}

fn fit(slash: Slash<'_>, at: [f64; 2], plain: &[(u32, [f64; 2])]) -> Fit {
    let mut near = plain
        .iter()
        .map(|(number, [lon, lat])| (haversine_m(at[0], at[1], *lon, *lat), *number))
        .filter(|(distance, _)| *distance <= NEIGHBOUR_RADIUS_M)
        .collect::<Vec<_>>();
    if near.is_empty() {
        return Fit::Alone;
    }
    near.sort_by(|a, b| a.0.total_cmp(&b.0).then(a.1.cmp(&b.1)));
    near.truncate(NEIGHBOURS);
    let miss = |side: u32| {
        near.iter()
            .map(|(_, number)| side.abs_diff(*number))
            .min()
            .expect("near is not empty")
    };
    let (left, right) = (miss(slash.left), miss(slash.right));
    let off = |bad: u32, good: u32| bad > OFF_STREET_GAP.max(OFF_STREET_RATIO * good);
    if off(left, right) {
        let building_among = near
            .iter()
            .any(|(_, number)| (slash.left..=slash.right).contains(number));
        return if building_among {
            Fit::Clear(Reading::UnitFirst)
        } else {
            Fit::Both
        };
    }
    if off(right, left) {
        return Fit::Clear(Reading::NumberFirst);
    }
    Fit::Both
}

#[derive(Debug, Default, Clone, Copy)]
struct Votes {
    unit_first: usize,
    number_first: usize,
}

impl Votes {
    fn add(&mut self, fit: Fit) {
        match fit {
            Fit::Clear(Reading::UnitFirst) => self.unit_first += 1,
            Fit::Clear(Reading::NumberFirst) => self.number_first += 1,
            Fit::Both | Fit::Alone => {}
        }
    }

    fn settled(self, least: usize) -> Option<Reading> {
        let total = self.unit_first + self.number_first;
        if total < least {
            return None;
        }
        let agreed = |count: usize| count as f64 >= AGREEMENT * total as f64;
        if agreed(self.unit_first) {
            Some(Reading::UnitFirst)
        } else if agreed(self.number_first) {
            Some(Reading::NumberFirst)
        } else {
            None
        }
    }
}

pub(super) trait SlashRow: Ord {
    fn pending(&self) -> &PendingAddress;
    fn replace_fields(&mut self, fields: &AddressComponents);
}

pub(super) const fn cell_row_bytes<T: SlashRow>() -> usize {
    2 * (std::mem::size_of::<T>()
        + std::mem::size_of::<std::ops::Range<usize>>()
        + std::mem::size_of::<Option<(usize, Fit)>>()
        + std::mem::size_of::<Votes>()
        + std::mem::size_of::<(u32, [f64; 2])>())
}

impl SlashRow for PendingAddress {
    fn pending(&self) -> &PendingAddress {
        self
    }

    fn replace_fields(&mut self, fields: &AddressComponents) {
        *self = self.restated(fields);
    }
}

impl SlashRow for AddressBookRow {
    fn pending(&self) -> &PendingAddress {
        &self.address
    }

    fn replace_fields(&mut self, fields: &AddressComponents) {
        self.address = self.address.restated(fields);
        self.payload = None;
    }
}

fn read_cell<T: SlashRow>(
    cell: &mut [T],
    counts: &mut SlashNumberCounts,
    is_parcel: impl Fn(&PendingAddress) -> bool,
) {
    let mut groups = Vec::new();
    let mut start = 0;
    for index in 1..=cell.len() {
        if index == cell.len() || !cell[index].pending().same_group(cell[start].pending()) {
            groups.push(start..index);
            start = index;
        }
    }

    let mut fits = vec![None; cell.len()];
    let mut street_votes = vec![Votes::default(); groups.len()];
    let mut cell_votes = Votes::default();
    for (group_index, group) in groups.iter().enumerate() {
        if !cell[group.clone()]
            .iter()
            .map(SlashRow::pending)
            .any(|pending| !is_parcel(pending) && parse_slash(pending.fields().number).is_some())
        {
            continue;
        }
        let plain = cell[group.clone()]
            .iter()
            .map(SlashRow::pending)
            .filter(|pending| !is_parcel(pending))
            .filter_map(|pending| {
                Some((
                    leading_number(pending.fields().number.trim())?,
                    pending.point,
                ))
            })
            .collect::<Vec<_>>();
        for index in group.clone() {
            let row = cell[index].pending();
            if is_parcel(row) {
                continue;
            }
            let fields = row.fields();
            let Some(slash) = parse_slash(fields.number) else {
                continue;
            };
            let found = fit(slash, row.point, &plain);
            street_votes[group_index].add(found);
            cell_votes.add(found);
            fits[index] = Some((group_index, found));
        }
    }
    if fits.iter().all(Option::is_none) {
        return;
    }

    let mut changed = false;
    for (index, fit) in fits.into_iter().enumerate() {
        let Some((group_index, fit)) = fit else {
            continue;
        };
        let reading = match fit {
            Fit::Clear(reading) => Some(reading),
            Fit::Both | Fit::Alone => street_votes[group_index]
                .settled(STREET_VOTES)
                .or_else(|| cell_votes.settled(CELL_VOTES))
                .or_else(|| (fit == Fit::Both).then_some(Reading::NumberFirst)),
        };
        match reading {
            Some(Reading::UnitFirst) => {
                counts.unit_first += 1;
                let mut address = cell[index].pending().address();
                let Slash { unit, number, .. } =
                    parse_slash(&address.number).expect("a slash number");
                let (unit, number) = (unit.to_string(), number.to_string());
                address.unit.get_or_insert(unit);
                address.number = number;
                cell[index].replace_fields(&address);
                changed = true;
            }
            Some(Reading::NumberFirst) => counts.number_first += 1,
            None => counts.unresolved += 1,
        }
    }
    if changed {
        cell.sort();
    }
}

pub(super) fn read_slash_numbers<T: SlashRow>(
    addresses: impl Iterator<Item = Result<T>>,
    counts: &mut SlashNumberCounts,
    is_parcel: impl Fn(&PendingAddress) -> bool,
    mut emit: impl FnMut(T) -> Result<()>,
) -> Result<()> {
    let mut cell: Vec<T> = Vec::new();
    for address in addresses {
        let address = address?;
        if cell
            .first()
            .is_some_and(|first| !first.pending().same_cell(address.pending()))
        {
            read_cell(&mut cell, counts, &is_parcel);
            cell.drain(..).try_for_each(&mut emit)?;
        }
        cell.push(address);
    }
    read_cell(&mut cell, counts, &is_parcel);
    cell.drain(..).try_for_each(emit)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::builder::osm::book::BookFile;
    use crate::{
        builder::osm::{
            ADDRESS_BOOK_PART_BYTES, ADDRESS_PAYLOAD_DECODE_GROWTH, write_address_book,
            write_address_ranges,
        },
        extsort::{ExternalSorter, RangeMemory, RangedSort, Scratch, Spill},
        memory::MemoryBudget,
        record::{
            AddressComponents, AddressRecord, LocationPrecision, ObjectType, SourceProvenance,
        },
        test_support::TempDir,
    };

    fn pending(id: i64, number: &str, street: &str, lat: f64) -> PendingAddress {
        let record = AddressRecord {
            building: None,
            access: Vec::new(),
            disputed: false,
            street_postcodes: Vec::new(),
            address: AddressComponents {
                block_number_len: None,
                number: number.to_string(),
                street: Some(street.to_string()),
                place: None,
                unit: None,
                locality: None,
                areas: Vec::new(),
                region: None,
                postcode: None,
                country: None,
            },
            geometry: geojson::Geometry::new(geojson::GeometryValue::Point {
                coordinates: vec![176.25, lat].into(),
            }),
            location_precision: LocationPrecision::Point,
            source: SourceProvenance::osm(ObjectType::Node, id),
        };
        PendingAddress::new(&record, id as u64, 0).expect("pending")
    }

    fn read(addresses: &[(&str, &str, f64)]) -> (Vec<(String, Option<String>)>, SlashNumberCounts) {
        let mut cell = addresses
            .iter()
            .enumerate()
            .map(|(index, (number, street, lat))| pending(index as i64, number, street, *lat))
            .collect::<Vec<_>>();
        cell.sort();
        let mut counts = SlashNumberCounts::default();
        read_cell(&mut cell, &mut counts, |_| false);
        let numbers = cell
            .iter()
            .map(|pending| {
                let address = pending.address();
                (address.number, address.unit)
            })
            .collect();
        (numbers, counts)
    }

    #[test]
    fn spilled_book_ranges_keep_slash_cells_and_positions_in_order() {
        let dir = TempDir::new("address-book-ranges");
        let serial_scratch = Scratch::create(dir.join("serial")).expect("serial scratch");
        let ranged_scratch = Scratch::create(dir.join("ranged")).expect("ranged scratch");
        let resumed_scratch = Scratch::create(dir.join("resumed")).expect("resumed scratch");
        let memory = MemoryBudget::new(128 << 20);
        let build_sorter = |scratch: &std::sync::Arc<Scratch>| {
            let mut sorter = ExternalSorter::new(scratch, "addresses", &memory, 512 << 10)
                .merge_within(128 << 20);
            let mut sequence = 0;
            for at in (0..64).rev() {
                let lat = -38.138 + f64::from(at) * 0.03;
                for row in (0..71).rev() {
                    let point = lat + f64::from(row) / 1_000_000.0;
                    sorter
                        .push(pending(sequence, "42", "Różana", point))
                        .expect("repeated street");
                    sequence += 1;
                }
                for number in ["1345", "10/1367", "1367", "1400"] {
                    sorter
                        .push(pending(sequence, number, "Eruera Street", lat))
                        .expect("slash street");
                    sequence += 1;
                }
            }
            sorter
        };
        let mut serial_counts = SlashNumberCounts::default();
        let serial = rayon::ThreadPoolBuilder::new()
            .num_threads(1)
            .build()
            .expect("serial pool")
            .install(|| {
                write_address_book(
                    build_sorter(&serial_scratch),
                    &serial_scratch,
                    &mut serial_counts,
                    |_| false,
                )
                .expect("serial book")
            });
        let mut parallel_counts = SlashNumberCounts::default();
        let (parallel, parts) = rayon::ThreadPoolBuilder::new()
            .num_threads(4)
            .build()
            .expect("parallel pool")
            .install(|| {
                let sorter = build_sorter(&ranged_scratch);
                assert!(
                    (2..64).contains(&sorter.stats().runs),
                    "{:?}",
                    sorter.stats()
                );
                let RangedSort::Ranges(ranges) = sorter
                    .finish_ranges(RangeMemory {
                        output_bytes: ADDRESS_BOOK_PART_BYTES,
                        cell_row_bytes: cell_row_bytes::<AddressBookRow>(),
                        raw_multiplier: ADDRESS_PAYLOAD_DECODE_GROWTH,
                    })
                    .expect("partition spills")
                else {
                    panic!("the fixture needs multiple address ranges");
                };
                let parts = ranges.len();
                let book =
                    write_address_ranges(ranges, &ranged_scratch, &mut parallel_counts, &|_| false)
                        .expect("write ranged book");
                (book, parts)
            });
        assert!(parts > 1);
        assert_eq!(serial_counts.unit_first, 64);
        assert_eq!(serial_counts, parallel_counts);
        let rows = |book: &BookFile<PendingAddress>| {
            let mut rows = Vec::new();
            book.map_items(
                |at, address| {
                    let mut bytes = Vec::new();
                    address.encode(&mut bytes);
                    (at, bytes)
                },
                |row| {
                    rows.push(row);
                    Ok(())
                },
            )
            .expect("rows");
            rows
        };
        let serial_rows = rows(&serial);
        assert_eq!(serial_rows.len(), 64 * 75);
        assert_eq!(parallel.files().len(), parts);
        assert_eq!(rows(&parallel), serial_rows);
        let mut sorter = build_sorter(&resumed_scratch);
        let state = sorter.checkpoint().expect("address checkpoint");
        let files = state.files(&resumed_scratch).collect::<Vec<_>>();
        let path = resumed_scratch.path().to_owned();
        resumed_scratch
            .commit(&files, b"{}")
            .expect("commit addresses");
        drop(sorter);
        drop(resumed_scratch);
        let resumed_scratch = Scratch::reopen(&path, &files, 1_000).expect("resume scratch");
        let restored = ExternalSorter::restore(&resumed_scratch, &memory, 128 << 20, &state)
            .expect("restore addresses");
        let mut resumed_counts = SlashNumberCounts::default();
        let resumed =
            write_address_book(restored, &resumed_scratch, &mut resumed_counts, |_| false)
                .expect("resume address book");
        assert_eq!(serial_counts, resumed_counts);
        assert_eq!(rows(&resumed), serial_rows);
        let positions = [0, 63, 64, 65, 1_199, 4_799];
        let expected = serial.lookup(positions.to_vec()).expect("serial positions");
        let actual = parallel
            .lookup(positions.to_vec())
            .expect("parallel positions");
        for at in positions {
            assert_eq!(actual.get(at).unwrap(), expected.get(at).unwrap());
        }
        assert_eq!(ranged_scratch.owner("addresses").traffic().live_bytes, 0);
        resumed_scratch.complete();
    }

    #[test]
    fn parses_slash_numbers() {
        assert_eq!(
            parse_slash("10/1367"),
            Some(Slash {
                left: 10,
                right: 1367,
                unit: "10",
                number: "1367"
            })
        );
        assert_eq!(
            parse_slash("1b / 567").map(|s| (s.unit, s.number)),
            Some(("1b", "567"))
        );
        assert_eq!(parse_slash("3/12A").map(|s| s.right), Some(12));
        for number in ["12 1/2", "12-14/3", "1/2/34", "A/12", "10/", "/12", "12"] {
            assert_eq!(parse_slash(number), None, "{number}");
        }
    }

    #[test]
    fn a_flat_is_its_buildings_number_and_its_unit() {
        let (numbers, counts) = read(&[
            ("1345", "Eruera Street", -38.1380),
            ("10/1367", "Eruera Street", -38.1382),
            ("1367", "Eruera Street", -38.1383),
            ("1400", "Eruera Street", -38.1386),
        ]);
        assert_eq!(
            numbers,
            [
                ("1345".to_string(), None),
                ("1367".to_string(), None),
                ("1367".to_string(), Some("10".to_string())),
                ("1400".to_string(), None),
            ]
        );
        assert_eq!(
            counts,
            SlashNumberCounts {
                unit_first: 1,
                ..Default::default()
            }
        );
    }

    #[test]
    fn a_range_keeps_its_numbers() {
        let (numbers, counts) = read(&[
            ("53", "Marszałkowska", 52.2300),
            ("55/73", "Marszałkowska", 52.2302),
            ("75", "Marszałkowska", 52.2304),
            ("2/14", "Prosta", 52.2300),
            ("18", "Prosta", 52.2302),
        ]);
        assert!(
            numbers.iter().all(|(_, unit)| unit.is_none()),
            "{numbers:?}"
        );
        assert!(numbers.iter().any(|(number, _)| number == "55/73"));
        assert!(numbers.iter().any(|(number, _)| number == "2/14"));
        assert_eq!(
            counts,
            SlashNumberCounts {
                number_first: 2,
                ..Default::default()
            }
        );
    }

    #[test]
    fn a_street_settles_the_flats_its_neighbours_leave_open() {
        let (numbers, _) = read(&[
            ("120", "Opawa Road", -43.5500),
            ("1/124", "Opawa Road", -43.5501),
            ("2/124", "Opawa Road", -43.5502),
            ("124", "Opawa Road", -43.5503),
            ("2/7", "Opawa Road", -43.5504),
            ("128", "Opawa Road", -43.5505),
        ]);
        assert!(
            numbers.contains(&("7".to_string(), Some("2".to_string()))),
            "{numbers:?}"
        );
        assert!(numbers.contains(&("124".to_string(), Some("1".to_string()))));
    }

    #[test]
    fn a_number_with_no_neighbours_is_kept() {
        let (numbers, counts) = read(&[("10/1367", "Lonely Road", -38.0)]);
        assert_eq!(numbers, [("10/1367".to_string(), None)]);
        assert_eq!(
            counts,
            SlashNumberCounts {
                unresolved: 1,
                ..Default::default()
            }
        );
    }

    #[test]
    fn slash_recovery_keeps_parcel_numbers_and_ignores_their_votes() {
        let mut cell = vec![
            pending(1, "1182", "Eruera Street", -38.1383),
            pending(2, "2/1182", "Eruera Street", -38.1383).numbered(2, 1),
            pending(3, "1367", "Eruera Street", -38.1384),
            pending(4, "10/1367", "Eruera Street", -38.1384),
            pending(5, "3000", "Albert Street", -38.1383).numbered(5, 1),
            pending(6, "2/3000", "Albert Street", -38.1383),
        ];
        cell.sort();
        let mut counts = SlashNumberCounts::default();
        read_cell(&mut cell, &mut counts, |row| row.source.dataset == 1);
        let address = |seq| {
            cell.iter()
                .find(|row| row.seq == seq)
                .expect("row")
                .address()
        };
        assert_eq!(address(2).number, "2/1182");
        assert_eq!(address(2).unit, None);
        assert_eq!(address(4).number, "1367");
        assert_eq!(address(4).unit.as_deref(), Some("10"));
        assert_eq!(address(6).number, "2/3000");
        assert_eq!(address(6).unit, None);
        assert_eq!(counts.unit_first, 1);
        assert_eq!(counts.unresolved, 1);
    }

    #[test]
    fn an_addr_unit_tag_wins_over_the_slash_unit() {
        let mut cell = vec![
            pending(1, "1367", "Eruera Street", -38.1383),
            pending(2, "10/1367", "Eruera Street", -38.1382),
        ];
        let mut address = cell[1].address();
        address.unit = Some("Flat 10".to_string());
        cell[1] = cell[1].restated(&address);
        cell.sort();
        read_cell(&mut cell, &mut SlashNumberCounts::default(), |_| false);
        let units = cell
            .iter()
            .map(|pending| pending.address().unit)
            .collect::<Vec<_>>();
        assert!(units.contains(&Some("Flat 10".to_string())), "{units:?}");
    }
}
