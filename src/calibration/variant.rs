use crate::text_index::STREET_TYPE_ABBREVIATIONS;

pub(super) fn abbreviation(word: &str) -> Option<&'static str> {
    STREET_TYPE_ABBREVIATIONS
        .iter()
        .find(|(_, full)| *full == word)
        .map(|(short, _)| *short)
}

pub(super) fn typo(token: &mut String, rng: &mut Rng) {
    let mut chars = token.chars().collect::<Vec<_>>();
    match rng.below(3) {
        0 => {
            let position = rng.below(chars.len());
            match substitute(&chars, chars[position], rng) {
                Some(replacement) => chars[position] = replacement,
                None => {
                    chars.remove(position);
                }
            }
        }
        1 => {
            chars.remove(rng.below(chars.len()));
        }
        _ => {
            let swappable = (0..chars.len() - 1)
                .filter(|&position| chars[position] != chars[position + 1])
                .collect::<Vec<_>>();
            if swappable.is_empty() {
                chars.remove(rng.below(chars.len()));
            } else {
                let position = swappable[rng.below(swappable.len())];
                chars.swap(position, position + 1);
            }
        }
    }
    *token = chars.into_iter().collect();
}

fn substitute(chars: &[char], original: char, rng: &mut Rng) -> Option<char> {
    let alphabet = if original.is_ascii_lowercase() {
        ('a'..='z').collect::<Vec<_>>()
    } else if ('а'..='я').contains(&original) {
        ('а'..='я').collect()
    } else {
        let mut own = chars.to_vec();
        own.sort_unstable();
        own.dedup();
        own
    };
    let choices = alphabet
        .into_iter()
        .filter(|&character| character != original)
        .collect::<Vec<_>>();
    (!choices.is_empty()).then(|| choices[rng.below(choices.len())])
}

#[derive(Debug)]
pub(super) struct Rng(u64);

impl Rng {
    pub(super) fn new(seed: u64) -> Self {
        Self(seed)
    }

    fn next(&mut self) -> u64 {
        self.0 = self.0.wrapping_add(0x9e37_79b9_7f4a_7c15);
        let mut z = self.0;
        z = (z ^ (z >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
        z ^ (z >> 31)
    }

    pub(super) fn below(&mut self, bound: usize) -> usize {
        ((u128::from(self.next()) * bound as u128) >> 64) as usize
    }

    pub(super) fn coin(&mut self) -> bool {
        self.next() >> 63 == 1
    }

    pub(super) fn shuffle<T>(&mut self, items: &mut [T]) {
        for index in (1..items.len()).rev() {
            items.swap(index, self.below(index + 1));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn substitutions_stay_in_the_script() {
        let mut rng = Rng::new(1);
        for _ in 0..100 {
            let latin = substitute(&['a', 'b'], 'a', &mut rng).expect("letter");
            assert!(latin.is_ascii_lowercase() && latin != 'a');
            let cyrillic = substitute(&['д'], 'д', &mut rng).expect("letter");
            assert!(('а'..='я').contains(&cyrillic) && cyrillic != 'д');
            let other = substitute(&['ü', 'ß', 'ü'], 'ü', &mut rng).expect("letter");
            assert_eq!(other, 'ß');
        }
        assert_eq!(substitute(&['ü', 'ü'], 'ü', &mut rng), None);
    }
}
