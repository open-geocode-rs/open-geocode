use std::{cell::RefCell, collections::BTreeSet, sync::OnceLock};

use super::placement::{Area, Stand, Stated, StatedPlaces, Tier, Verdict, forms};
use super::*;
use crate::pack::places::{self, Kind};

pub(super) const SETTING: &str = "OG_PLACE_SHADOW";

pub(super) fn enabled() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| std::env::var_os(SETTING).is_some_and(|value| value != "0"))
}

thread_local! {
    static PIECES: RefCell<HashMap<String, Vec<u32>>> = RefCell::default();
}

fn describe(plan: &QueryPlan) -> String {
    let mut text = Vec::new();
    if let Some(number) = &plan.house_number {
        text.push(number.text.clone());
    }
    text.extend(plan.subject.iter().map(|word| word.text.clone()));
    for part in &plan.context {
        text.push(format!("{}/{:?}", part.words.join(" "), part.label));
    }
    text.join(" ")
}

fn looked_up(table: &places::Reader, names: &[Vec<String>]) -> Result<Vec<u32>> {
    let key = format!("{names:?}");
    if let Some(held) = PIECES.with(|pieces| pieces.borrow().get(&key).cloned()) {
        return Ok(held);
    }
    let mut ids = Vec::new();
    for name in names {
        for form in forms(name, None) {
            for id in table.exact(&form) {
                if !ids.contains(&id)
                    && !matches!(table.entry(id)?.kind, Kind::Postal | Kind::Named)
                {
                    ids.push(id);
                }
            }
        }
    }
    PIECES.with(|pieces| pieces.borrow_mut().insert(key, ids.clone()));
    Ok(ids)
}

struct Piece<'s> {
    tier: &'static str,
    stated: &'s Stated,
    ids: Vec<u32>,
}

fn pieces<'s>(table: &places::Reader, places: &'s StatedPlaces) -> Result<Vec<Piece<'s>>> {
    let named = [
        ("region", &places.region),
        ("district", &places.district),
        ("town", &places.town),
        ("detail", &places.detail),
        ("region_town", &places.region_town),
    ];
    let mut pieces = Vec::new();
    for (tier, stated) in named {
        if let Some(stated) = stated {
            pieces.push(Piece {
                tier,
                stated,
                ids: looked_up(table, &stated.names)?,
            });
        }
    }
    let raw = pieces
        .iter()
        .map(|piece| piece.ids.clone())
        .collect::<Vec<_>>();
    for (index, piece) in pieces.iter_mut().enumerate() {
        let others = raw
            .iter()
            .enumerate()
            .filter(|(other, ids)| *other != index && !ids.is_empty())
            .map(|(_, ids)| ids)
            .collect::<Vec<_>>();
        let mut kept = Vec::new();
        for &id in &piece.ids {
            let extent = table.extent(id)?;
            let mut nests = true;
            for other in &others {
                let mut any = false;
                for &with in *other {
                    if table.extent(with)?.intersects(&extent) {
                        any = true;
                        break;
                    }
                }
                nests &= any;
            }
            if nests {
                kept.push(id);
            }
        }
        if !kept.is_empty() {
            piece.ids = kept;
        }
    }
    Ok(pieces)
}

fn tier_name(tier: Tier) -> &'static str {
    match tier {
        Tier::Country => "country",
        Tier::Region => "region",
        Tier::District => "district",
        Tier::Town => "town",
    }
}

fn table_tier(table: &places::Reader, id: u32) -> Result<&'static str> {
    Ok(match table.entry(id)?.tier {
        Some(PlaceLayer::Country) => "country",
        Some(PlaceLayer::Region | PlaceLayer::SubRegion) => "region",
        Some(PlaceLayer::District | PlaceLayer::SubDistrict) => "district",
        Some(_) => "town",
        None => "postcode",
    })
}

fn log(line: &serde_json::Value) {
    eprintln!("PLACE-SHADOW {line}");
}

pub(super) fn resolve(
    table: &places::Reader,
    plan: &QueryPlan,
    places: &StatedPlaces,
    coded: bool,
) -> Result<()> {
    for piece in pieces(table, places)? {
        let today = piece
            .stated
            .ids
            .iter()
            .map(|area: &Area| area.id)
            .collect::<BTreeSet<_>>();
        let mut rows = BTreeSet::new();
        let mut tiers = BTreeSet::new();
        for &id in &piece.ids {
            rows.insert(table.entry(id)?.row);
            tiers.insert(table_tier(table, id)?);
        }
        if today == rows {
            continue;
        }
        let today_tiers = piece
            .stated
            .ids
            .iter()
            .map(|area| tier_name(area.tier))
            .collect::<BTreeSet<_>>();
        let class = if coded && piece.tier == "region" {
            "code reading differs"
        } else if today.is_empty() {
            "id missing today"
        } else if rows.is_empty() {
            "id missing in the table"
        } else if today_tiers != tiers {
            "tier differs"
        } else if today.is_subset(&rows) {
            "table adds ids"
        } else if rows.is_subset(&today) {
            "table drops ids"
        } else {
            "ids differ"
        };
        log(&serde_json::json!({
            "step": "resolve",
            "class": class,
            "query": describe(plan),
            "piece": piece.tier,
            "names": piece.stated.names,
            "today": today,
            "today_tiers": today_tiers,
            "table": rows,
            "table_tiers": tiers,
        }));
    }
    Ok(())
}

pub(super) fn judge(
    table: &places::Reader,
    pack: &pack::Reader,
    places: &StatedPlaces,
    hit: &TextSearchHit,
    verdict: Verdict,
) -> Result<()> {
    let row = hit.record_id;
    let tuple = pack
        .records()
        .header(row)?
        .context
        .map(|context| context.tuple_id);
    let own = table.by_row(row)?;
    for piece in pieces(table, places)? {
        let today = match piece.tier {
            "region" | "region_town" => verdict.region,
            "district" => verdict.district,
            "town" => verdict.town,
            _ => verdict.detail,
        };
        let Some(today) = today else {
            continue;
        };
        if today == Stand::Silent || piece.ids.is_empty() {
            continue;
        }
        let mut held = None;
        for &id in &piece.ids {
            let extent = table.extent(id)?;
            if table.entry(id)?.row == row {
                held = Some("is the place");
            } else if tuple.is_some_and(|tuple| extent.contains(tuple)) {
                held = Some("tuple in extent");
            } else if let Some(own) = own
                && table.extent(own)?.intersects(&extent)
            {
                held = Some("extents meet");
            }
            if held.is_some() {
                break;
            }
        }
        let today_holds = matches!(today, Stand::Holds | Stand::Partly);
        if today_holds == held.is_some() {
            continue;
        }
        log(&serde_json::json!({
            "step": "judge",
            "class": "membership differs",
            "direction": if today_holds { "today holds, table outside" } else { "today outside, table holds" },
            "piece": piece.tier,
            "names": piece.stated.names,
            "today": format!("{today:?}"),
            "record": hit.record.label,
            "row": row,
            "layer": hit.record.layer,
            "placement": format!("{:?}", verdict.placement),
            "how": held,
            "today_ids": piece.stated.ids.len(),
            "locality": hit.record.address.locality,
            "region_text": hit.record.address.region,
        }));
    }
    Ok(())
}
