use std::path::Path;

use crate::{
    builder::progress::{BuildStage, Progress},
    error::Result,
    pack::LanguageNames,
};

use super::super::{
    address::collect_clean_tags,
    boundary::{LinkedTown, is_part_of_a_town, town_rank},
    locations::degrees,
    pbf::for_each_block,
    tags::{alternate_names, item, language_names},
};

#[derive(Clone, Debug, PartialEq)]
pub(crate) struct PlacePoint {
    pub(crate) node: i64,
    pub(crate) rank: Option<u8>,
    pub(crate) name: String,
    pub(crate) alt_names: Vec<String>,
    pub(crate) language_names: LanguageNames,
    pub(crate) item: Option<u32>,
    pub(crate) point: [f64; 2],
}

impl PlacePoint {
    pub(crate) fn town(&self, rank: u8) -> LinkedTown {
        LinkedTown {
            rank,
            name: self.name.clone(),
            alt_names: self.alt_names.clone(),
            language_names: self.language_names.clone(),
        }
    }
}

fn place<'a>(
    node: i64,
    at: [i32; 2],
    tags: impl Iterator<Item = (&'a str, &'a str)> + Clone,
) -> Option<PlacePoint> {
    tags.clone().find(|(key, _)| *key == "place")?;
    let tags = collect_clean_tags(tags);
    let kind = tags.get("place")?;
    let rank = town_rank(kind);
    if rank.is_none() && !is_part_of_a_town(kind) {
        return None;
    }
    let name = tags.get("name")?;
    Some(PlacePoint {
        node,
        rank,
        name: name.clone(),
        alt_names: alternate_names(&tags, name),
        language_names: language_names(&tags),
        item: item(&tags, "wikidata"),
        point: at.map(degrees),
    })
}

pub(super) fn read(input: &Path, progress: &Progress) -> Result<Vec<PlacePoint>> {
    let mut places = Vec::new();
    for_each_block(
        input,
        progress,
        BuildStage::Scan,
        None,
        |_, block| {
            let mut rows = Vec::new();
            for group in block.groups() {
                for node in group.nodes() {
                    let at = [node.decimicro_lon(), node.decimicro_lat()];
                    rows.extend(place(node.id(), at, node.tags()));
                }
                for node in group.dense_nodes() {
                    let at = [node.decimicro_lon(), node.decimicro_lat()];
                    rows.extend(place(node.id(), at, node.tags()));
                }
            }
            Ok(rows)
        },
        |rows| {
            places.extend(rows);
            Ok(())
        },
    )?;
    Ok(places)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_named_towns_and_parts_of_towns_are_places_an_area_can_be_linked_to() {
        let rank = |tags: &[(&str, &str)]| {
            place(7, [0, 0], tags.iter().copied()).map(|place| place.rank.is_some())
        };
        assert_eq!(rank(&[("place", "village"), ("name", "Ashby")]), Some(true));
        assert_eq!(rank(&[("place", "suburb"), ("name", "Ashby")]), Some(false));
        assert_eq!(rank(&[("place", "island"), ("name", "Ashby")]), None);
        assert_eq!(rank(&[("place", "village")]), None);
        assert_eq!(rank(&[("name", "Ashby")]), None);
    }
}
