use std::{
    hash::{Hash, Hasher},
    path::Path,
};

use axum::{
    extract::{Request, State},
    http::{HeaderMap, HeaderValue, Method, StatusCode, Uri, header},
    middleware::Next,
    response::{IntoResponse, Response},
};
use xxhash_rust::xxh3::Xxh3;

use crate::{
    error::{IoPathExt, Result},
    http::server::AppState,
    pack::Reader,
    search::{confidence::Model, rank::Ranker, sidecar},
};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct AnswerSource(u64);

impl AnswerSource {
    pub(crate) fn of(program: &Path, pack: &Reader) -> Result<Self> {
        let file = program.metadata().at("failed to read", program)?;
        let mut hasher = Xxh3::new();
        (program, file.len(), file.modified()?).hash(&mut hasher);
        pack.container().fingerprint().hash(&mut hasher);
        for model in [Model::path(pack.path()), Ranker::path(pack.path())] {
            sidecar::read(&model)?.hash(&mut hasher);
        }
        Ok(Self(hasher.finish()))
    }

    fn etag(self, lookup: &Uri) -> HeaderValue {
        let mut hasher = Xxh3::new();
        (self.0, lookup.path(), lookup.query()).hash(&mut hasher);
        HeaderValue::from_str(&format!("W/\"{:016x}\"", hasher.finish()))
            .expect("hex digits fit a header")
    }
}

pub(crate) async fn revalidate(
    State(state): State<AppState>,
    request: Request,
    next: Next,
) -> Response {
    if request.method() != Method::GET {
        return next.run(request).await;
    }
    let etag = state.answer_source().etag(request.uri());
    let mut response = if client_holds(request.headers(), &etag) {
        (
            StatusCode::NOT_MODIFIED,
            [(header::VARY, "accept-encoding")],
        )
            .into_response()
    } else {
        next.run(request).await
    };
    if matches!(response.status(), StatusCode::OK | StatusCode::NOT_MODIFIED) {
        let headers = response.headers_mut();
        headers.insert(header::ETAG, etag);
        headers.insert(header::CACHE_CONTROL, HeaderValue::from_static("no-cache"));
    }
    response
}

fn client_holds(headers: &HeaderMap, etag: &HeaderValue) -> bool {
    headers
        .get_all(header::IF_NONE_MATCH)
        .iter()
        .flat_map(|tags| tags.as_bytes().split(|byte| *byte == b','))
        .any(|tag| tag.trim_ascii() == etag.as_bytes())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        pack::fixture::PackFixture, search::test_corpus::street_record, test_support::TempDir,
    };

    #[test]
    fn a_new_program_or_model_beside_the_same_pack_is_another_source() {
        let dir = TempDir::new("answer-source");
        let mut writer = PackFixture::create(&dir).expect("writer");
        writer
            .add(&street_record("osm:way:1", "King Street").into(), None)
            .expect("street");
        writer.finish().expect("finish");
        let pack = Reader::open(&dir).expect("pack");
        let program = dir.join("program");
        std::fs::write(&program, "first").expect("write");
        let source = || AnswerSource::of(&program, &pack).expect("source");
        let mut last = source();
        assert_eq!(source(), last);

        for file in [
            program.clone(),
            Model::path(pack.path()),
            Ranker::path(pack.path()),
        ] {
            for bytes in ["another", "yet another"] {
                std::fs::write(&file, bytes).expect("write");
                let now = source();
                assert_ne!(now, last, "{} holds {bytes}", file.display());
                last = now;
            }
        }
    }
}
