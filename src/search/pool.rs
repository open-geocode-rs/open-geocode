use super::*;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Attempt {
    Scoped,
    Open,
}

impl Attempt {
    pub(super) const ALL: [Self; 2] = [Self::Scoped, Self::Open];

    pub(super) fn pass(self) -> Pass {
        match self {
            Self::Scoped => Pass::Street,
            Self::Open => Pass::Lenient,
        }
    }

    pub(super) fn best_pass(self) -> Pass {
        match self {
            Self::Scoped => Pass::Strict,
            Self::Open => Pass::Lenient,
        }
    }

    pub(super) fn searches(self, plan: &QueryPlan) -> bool {
        match self {
            Self::Scoped => true,
            Self::Open => plan.context.iter().any(|part| !part.is_postcode()),
        }
    }
}

pub(super) struct Session {
    deadline: Cell<Instant>,
    searches: Cell<usize>,
    pub(super) areas: RefCell<HashMap<RowIndex, Rc<RecordAreas>>>,
    pub(super) regions: RefCell<HashMap<RowIndex, Rc<[RowIndex]>>>,
    pub(super) chains: RefCell<HashMap<u32, Rc<Chain>>>,
    pub(super) homes: RefCell<HashMap<String, Rc<[RowIndex]>>>,
}

impl Session {
    pub(super) fn new(budget: Duration) -> Self {
        Self {
            deadline: Cell::new(Instant::now() + budget),
            searches: Cell::new(0),
            areas: RefCell::default(),
            regions: RefCell::default(),
            chains: RefCell::default(),
            homes: RefCell::default(),
        }
    }

    pub(super) fn allows_search(&self) -> bool {
        let searches = self.searches.get();
        if searches > 0 && (searches >= MAX_SEARCHES || Instant::now() >= self.deadline.get()) {
            return false;
        }
        self.searches.set(searches + 1);
        true
    }
}

pub(super) struct Offered<'o> {
    pub(super) session: &'o Session,
    pub(super) plan: &'o QueryPlan,
    pub(super) stated: &'o StatedPlaces,
    pub(super) postcode: &'o QueryPostcode,
    pub(super) hit: &'o TextSearchHit,
}

#[derive(Debug, Default)]
pub(super) struct PlacedOutside(HashMap<RowIndex, Vec<usize>>);

impl PlacedOutside {
    pub(super) fn note(&mut self, hit: &TextSearchHit, reading: usize) {
        if hit.placement.is_outside() && hit.features.dropped_words == 0 {
            let readings = self.0.entry(hit.record_id).or_default();
            if !readings.contains(&reading) {
                readings.push(reading);
            }
        }
    }

    pub(super) fn by_earlier(
        &self,
        hit: &TextSearchHit,
        reading: usize,
        stated: &[StatedPlaces],
    ) -> bool {
        !hit.placement.is_outside()
            && self.0.get(&hit.record_id).is_some_and(|earlier| {
                earlier.iter().any(|&first| {
                    first < reading
                        && (hit.features.dropped_words > 0
                            || !stated[reading].keeps_regions_of(&stated[first]))
                })
            })
    }
}

#[derive(Debug, Default)]
pub(super) struct Pool {
    pub(super) candidates: Vec<Candidate>,
}

#[derive(Debug)]
pub(super) struct Candidate {
    pub(super) hit: TextSearchHit,
    pub(super) reading: usize,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Pooled {
    Answer { confirmed: bool },
    Contradicted,
    Outside,
}

impl Pool {
    pub(super) fn weigh(&mut self, readings: &[Reading]) {
        let best = readings.first().map_or(0.0, |reading| reading.score);
        let top = self
            .candidates
            .iter()
            .map(|candidate| candidate.hit.score)
            .fold(0.0, Score::max);
        for candidate in &mut self.candidates {
            let signals = &mut candidate.hit.signals;
            signals.parse_gap = readings[candidate.reading].score - best;
            signals.text_share = if top > 0.0 {
                candidate.hit.score / top
            } else {
                0.0
            };
        }
    }

    pub(super) fn push(&mut self, reading: usize, mut hit: TextSearchHit, pooled: Pooled) {
        let confirmed = pooled == Pooled::Answer { confirmed: true };
        let contradicted = pooled == Pooled::Contradicted;
        hit.signals.reading = reading.min(usize::from(u8::MAX)) as u8;
        hit.signals.confirmed = confirmed;
        hit.signals.contradicted = contradicted;
        self.candidates.push(Candidate { hit, reading });
    }

    pub(super) fn found(&self, readings: &[Reading]) -> impl Iterator<Item = &Candidate> {
        self.candidates.iter().filter(|candidate| {
            candidate.hit.features.dropped_words == 0
                && Precision::of(
                    &candidate.hit,
                    readings[candidate.reading].plan.house_number.is_some(),
                ) <= Precision::Neighbour
        })
    }

    pub(super) fn found_inside(&self, readings: &[Reading], before: usize) -> bool {
        self.found(readings)
            .any(|candidate| candidate.reading < before && !candidate.hit.placement.is_outside())
    }
}
