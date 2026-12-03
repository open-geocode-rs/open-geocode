use std::{
    collections::HashMap,
    sync::{
        Arc, Condvar, Mutex,
        atomic::{AtomicU64, Ordering},
    },
    thread,
};

use crate::{
    batch,
    engine::{Answer, Engine, Hit},
};

pub(crate) enum Question {
    Search(String),
    Reverse { lat: f64, lon: f64 },
    Pasted(String),
    Addresses(Vec<String>),
}

pub(crate) enum Reply {
    Search {
        answer: Result<Answer, String>,
        reading: Vec<(String, &'static str)>,
    },
    Reverse(Result<Answer, String>),
    Pasted {
        rows: Vec<PastedRow>,
        note: String,
    },
    Addresses(Vec<Option<Hit>>),
}

pub(crate) struct PastedRow {
    pub input: String,
    pub answer: Option<Arc<Answer>>,
}

impl PastedRow {
    pub(crate) fn hit(&self) -> Option<&Hit> {
        self.answer.as_ref().and_then(|answer| answer.hits.first())
    }
}

pub(crate) struct Asker {
    shared: Arc<Shared>,
    asked: u64,
}

struct Shared {
    inbox: Mutex<Inbox>,
    wake: Condvar,
    newest: AtomicU64,
    settled: AtomicU64,
    answered: Mutex<Option<(u64, Reply)>>,
}

enum Inbox {
    Empty,
    Asked(u64, Question),
    Closed,
}

impl Asker {
    pub(crate) fn new(engine: Arc<Engine>) -> Self {
        let shared = Arc::new(Shared {
            inbox: Mutex::new(Inbox::Empty),
            wake: Condvar::new(),
            newest: AtomicU64::new(0),
            settled: AtomicU64::new(0),
            answered: Mutex::new(None),
        });
        {
            let shared = Arc::clone(&shared);
            thread::spawn(move || answer(&engine, &shared));
        }
        Self { shared, asked: 0 }
    }

    pub(crate) fn ask(&mut self, question: Question) {
        self.asked += 1;
        self.shared.newest.store(self.asked, Ordering::Relaxed);
        *self.shared.inbox.lock().expect("question lock") = Inbox::Asked(self.asked, question);
        self.shared.wake.notify_one();
    }

    pub(crate) fn forget(&mut self) {
        self.asked += 1;
        self.shared.newest.store(self.asked, Ordering::Relaxed);
        self.shared.settled.fetch_max(self.asked, Ordering::Relaxed);
        *self.shared.inbox.lock().expect("question lock") = Inbox::Empty;
    }

    pub(crate) fn take(&mut self) -> Option<Reply> {
        match self.shared.answered.lock().expect("answer lock").take() {
            Some((id, reply)) if id == self.asked => Some(reply),
            _ => None,
        }
    }

    pub(crate) fn busy(&self) -> bool {
        self.shared.settled.load(Ordering::Relaxed) < self.asked
    }
}

impl Drop for Asker {
    fn drop(&mut self) {
        *self.shared.inbox.lock().expect("question lock") = Inbox::Closed;
        self.shared.wake.notify_one();
    }
}

fn answer(engine: &Engine, shared: &Shared) {
    let mut known: HashMap<String, Option<Arc<Answer>>> = HashMap::new();
    loop {
        let (id, question) = {
            let mut inbox = shared.inbox.lock().expect("question lock");
            loop {
                match std::mem::replace(&mut *inbox, Inbox::Empty) {
                    Inbox::Closed => return,
                    Inbox::Asked(id, question) => break (id, question),
                    Inbox::Empty => inbox = shared.wake.wait(inbox).expect("question lock"),
                }
            }
        };
        let newest = || shared.newest.load(Ordering::Relaxed) == id;
        let reply = match question {
            Question::Search(query) => Some(Reply::Search {
                reading: engine.read(&query).parts,
                answer: engine.search(&query).map_err(|error| format!("{error:#}")),
            }),
            Question::Reverse { lat, lon } => Some(Reply::Reverse(
                engine
                    .reverse(lat, lon)
                    .map_err(|error| format!("{error:#}")),
            )),
            Question::Pasted(text) => {
                let (addresses, note) = batch::pasted_addresses(&text);
                let open = (!text.ends_with('\n')).then(|| addresses.len().saturating_sub(1));
                let mut rows = Vec::with_capacity(addresses.len());
                for (index, input) in addresses.into_iter().enumerate() {
                    if !newest() {
                        break;
                    }
                    let answer = match known.get(&input) {
                        Some(answer) => answer.clone(),
                        None => {
                            let answer = engine.geocode_address(&input).ok().map(Arc::new);
                            if open != Some(index) {
                                known.insert(input.clone(), answer.clone());
                            }
                            answer
                        }
                    };
                    rows.push(PastedRow { input, answer });
                }
                newest().then_some(Reply::Pasted { rows, note })
            }
            Question::Addresses(addresses) => Some(Reply::Addresses(
                addresses
                    .iter()
                    .map(|address| {
                        engine
                            .geocode_address(address)
                            .ok()
                            .and_then(|answer| answer.hits.into_iter().next())
                    })
                    .collect(),
            )),
        };
        if let Some(reply) = reply {
            *shared.answered.lock().expect("answer lock") = Some((id, reply));
        }
        shared.settled.fetch_max(id, Ordering::Relaxed);
    }
}
