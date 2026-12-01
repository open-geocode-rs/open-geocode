use super::{Field, Lattice, LatticeTagger};

impl LatticeTagger {
    pub(super) fn explicit_city_labels(&self, lattice: &Lattice, signed: &[bool]) -> Vec<bool> {
        if self.weights.profile.is_none()
            || !lattice
                .candidates
                .first()
                .is_some_and(|country| matches!(country.as_str(), "RU" | "UA"))
        {
            return Vec::new();
        }
        let units = &lattice.units;
        let tokens = &units.tokens;
        let mut roles = Vec::new();
        for (at, word) in tokens.words.iter().enumerate() {
            if !matches!(word.as_str(), "г" | "город" | "м" | "місто" | "с" | "село")
                || (at > 0 && !tokens.breaks[at])
            {
                continue;
            }
            if let Some((_, end, _)) = lattice
                .places
                .iter()
                .filter(|(start, end, _)| {
                    *start == at + 1
                        && (*end == tokens.words.len() || tokens.breaks[*end])
                        && !units.token_of[at..*end]
                            .iter()
                            .any(|&token| signed.get(token) == Some(&true))
                        && self
                            .dictionaries
                            .contains(Field::Locality, &units.key(*start, *end))
                })
                .max_by_key(|(_, end, _)| end)
            {
                roles.resize(tokens.words.len(), false);
                roles[at..*end].fill(true);
            }
        }
        roles
    }
}
