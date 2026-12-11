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

#[derive(Debug, Clone, Copy, PartialEq)]
pub(super) struct Evidence {
    pub(super) edits: u8,
    pub(super) pass: Pass,
    pub(super) confirmed: bool,
    pub(super) score: f32,
}

impl Evidence {
    fn key(self) -> (u8, Pass, bool) {
        (self.edits, self.pass, !self.confirmed)
    }

    pub(super) fn outweighs(self, other: Self) -> bool {
        self.key() < other.key() || (self.key() == other.key() && self.score > other.score)
    }

    pub(super) fn open(self) -> bool {
        self.edits > 0 || self.pass == Pass::Lenient || !self.confirmed
    }

    pub(super) fn beaten_by(self, pass: Pass) -> bool {
        self.edits > 0 || pass < self.pass || (pass == self.pass && !self.confirmed)
    }
}

pub(super) struct Session {
    deadline: Cell<Instant>,
    searches: Cell<usize>,
    pub(super) areas: RefCell<HashMap<RowIndex, Rc<RecordAreas>>>,
    pub(super) settlements: RefCell<HashMap<RowIndex, Rc<[Settlement]>>>,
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
            settlements: RefCell::default(),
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

#[derive(Debug, Default)]
pub(super) struct Pool {
    pub(super) candidates: Vec<Candidate>,
}

#[derive(Debug)]
pub(super) struct Candidate {
    pub(super) hit: TextSearchHit,
    pub(super) reading: usize,
    pub(super) confirmed: bool,
    pub(super) contradicted: bool,
    pub(super) outside: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Pooled {
    Answer { confirmed: bool },
    Contradicted,
    Outside,
}

impl Candidate {
    fn evidence(&self, readings: &[Reading]) -> Evidence {
        Evidence {
            edits: self.hit.features.edits,
            pass: self.hit.features.pass,
            confirmed: self.confirmed,
            score: readings[self.reading].score,
        }
    }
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
        self.candidates.push(Candidate {
            hit,
            reading,
            confirmed,
            contradicted,
            outside: pooled == Pooled::Outside,
        });
    }

    pub(super) fn answers(&self) -> bool {
        self.candidates
            .iter()
            .any(|candidate| !candidate.contradicted && !candidate.outside)
    }

    pub(super) fn take_outside(&mut self) -> Vec<Candidate> {
        let (outside, inside) = std::mem::take(&mut self.candidates)
            .into_iter()
            .partition(|candidate| candidate.outside);
        self.candidates = inside;
        outside
    }

    pub(super) fn settled(
        mut self,
        at: usize,
        readings: &[Reading],
        limit: usize,
    ) -> (Answer, Vec<Candidate>) {
        let settled = self.candidates.remove(at);
        let outside = self.take_outside();
        let mut hits = vec![settled.hit];
        let (answers, contradicting): (Vec<_>, Vec<_>) = self
            .candidates
            .into_iter()
            .partition(|candidate| !candidate.contradicted);
        for candidate in answers.into_iter().chain(contradicting) {
            if hits.len() < limit {
                push_new_record(&mut hits, candidate.hit);
            }
        }
        (Answer::of(&readings[settled.reading], hits), outside)
    }

    pub(super) fn chosen(self, readings: &[Reading], limit: usize) -> Option<Answer> {
        let best = self
            .candidates
            .iter()
            .filter(|candidate| !candidate.contradicted)
            .reduce(|held, candidate| {
                if candidate
                    .evidence(readings)
                    .outweighs(held.evidence(readings))
                {
                    candidate
                } else {
                    held
                }
            });
        let (reading, level) = match best {
            Some(best) => (
                best.reading,
                Some((best.hit.features.edits, best.hit.features.pass)),
            ),
            None => (self.candidates.first()?.reading, None),
        };
        let mut hits = Vec::<TextSearchHit>::new();
        let add = |hit: TextSearchHit, hits: &mut Vec<TextSearchHit>| {
            if hits.len() < limit {
                push_new_record(hits, hit);
            }
        };
        let (answers, contradicting): (Vec<_>, Vec<_>) = self
            .candidates
            .into_iter()
            .partition(|candidate| !candidate.contradicted);
        if let Some((edits, pass)) = level {
            let mut chosen = answers
                .into_iter()
                .filter(|candidate| {
                    candidate.reading == reading && candidate.hit.features.pass == pass
                })
                .collect::<Vec<_>>();
            chosen.sort_by_key(|candidate| candidate.hit.features.edits.max(edits));
            for candidate in chosen {
                add(candidate.hit, &mut hits);
            }
        }
        for candidate in contradicting {
            if level.is_none() || candidate.reading <= reading {
                add(candidate.hit, &mut hits);
            }
        }
        Some(Answer::of(&readings[reading], hits))
    }

    pub(super) fn ranked(
        self,
        ranker: &Ranker,
        readings: &[Reading],
        limit: usize,
    ) -> Option<Answer> {
        let mut scored = self
            .candidates
            .into_iter()
            .map(|candidate| (ranker.score(&candidate.hit), candidate))
            .collect::<Vec<_>>();
        scored.sort_by(|(left, _), (right, _)| right.total_cmp(left));
        let reading = scored.first()?.1.reading;
        let mut hits = Vec::<TextSearchHit>::new();
        for (score, candidate) in scored {
            if hits.len() >= limit {
                break;
            }
            let mut hit = candidate.hit;
            hit.signals.ranked = score;
            push_new_record(&mut hits, hit);
        }
        Some(Answer::of(&readings[reading], hits))
    }
}
