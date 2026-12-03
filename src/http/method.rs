use crate::http::problem::Problem;

pub(crate) async fn not_found() -> Problem {
    Problem::not_found()
}

pub(crate) async fn method_not_allowed() -> Problem {
    Problem::method_not_allowed("GET")
}
