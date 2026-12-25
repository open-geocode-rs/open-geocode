use super::PlaceLayer;

#[derive(Clone, Copy, Debug)]
pub(crate) struct ChainArea<K> {
    pub(crate) key: K,
    pub(crate) layer: PlaceLayer,
    pub(crate) secondary: Option<PlaceLayer>,
    pub(crate) admin_level: Option<u8>,
    pub(crate) size: f64,
}

pub(crate) type NamedTiers<K> = [Option<K>; PlaceLayer::ALL.len()];

pub(crate) fn name_chain<K: Copy + Ord>(
    areas: impl IntoIterator<Item = ChainArea<K>>,
) -> NamedTiers<K> {
    let mut admins = [None; PlaceLayer::ALL.len()];
    let mut places = [None; PlaceLayer::ALL.len()];
    let by_size = |a: ChainArea<K>, b: ChainArea<K>| {
        a.size.total_cmp(&b.size).then_with(|| a.key.cmp(&b.key))
    };
    let holds_a_tier =
        |area: &ChainArea<K>| area.layer != PlaceLayer::Place || area.admin_level.is_none();
    for area in areas.into_iter().filter(holds_a_tier) {
        let mut consider = |layer: PlaceLayer, admin_level: Option<u8>| {
            let index = layer as usize;
            let choices = if admin_level.is_some() {
                &mut admins
            } else {
                &mut places
            };
            if choices[index].is_none_or(|held: ChainArea<K>| {
                admin_level
                    .cmp(&held.admin_level)
                    .then_with(|| by_size(area, held))
                    .is_lt()
            }) {
                choices[index] = Some(ChainArea {
                    layer,
                    admin_level,
                    ..area
                });
            }
        };
        consider(area.layer, area.admin_level);
        if let Some(layer) = area.secondary {
            consider(layer, None);
        }
    }
    std::array::from_fn(|tier| {
        match (admins[tier], places[tier]) {
            (Some(admin), Some(place)) => Some(if by_size(admin, place).is_le() {
                admin
            } else {
                place
            }),
            (a, b) => a.or(b),
        }
        .map(|area| area.key)
    })
}
