//! The web UI, built into the binary so an install is one file. Setting
//! `static_dir` in the config serves it from disk instead (handy while
//! editing the page: no rebuild or restart needed).

use axum::http::{header, StatusCode, Uri};
use axum::response::{IntoResponse, Response};

/// (path, content type, body). Every file in static/ must be listed (a test checks).
const ASSETS: &[(&str, &str, &[u8])] = &[
    (
        "index.html",
        "text/html; charset=utf-8",
        include_bytes!("../static/index.html"),
    ),
    (
        "app.js",
        "text/javascript; charset=utf-8",
        include_bytes!("../static/app.js"),
    ),
    (
        "cw.js",
        "text/javascript; charset=utf-8",
        include_bytes!("../static/cw.js"),
    ),
    (
        "devices.js",
        "text/javascript; charset=utf-8",
        include_bytes!("../static/devices.js"),
    ),
    (
        "style.css",
        "text/css; charset=utf-8",
        include_bytes!("../static/style.css"),
    ),
];

pub async fn serve(uri: Uri) -> Response {
    let path = uri.path().trim_start_matches('/');
    let path = if path.is_empty() { "index.html" } else { path };
    match ASSETS.iter().find(|(p, _, _)| *p == path) {
        // no-cache: revalidate, so a new build's page never mixes with old scripts.
        Some((_, mime, body)) => (
            [
                (header::CONTENT_TYPE, *mime),
                (header::CACHE_CONTROL, "no-cache"),
            ],
            *body,
        )
            .into_response(),
        None => StatusCode::NOT_FOUND.into_response(),
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn every_static_file_is_embedded() {
        let dir = concat!(env!("CARGO_MANIFEST_DIR"), "/static");
        for e in std::fs::read_dir(dir).unwrap() {
            let name = e.unwrap().file_name().into_string().unwrap();
            assert!(
                super::ASSETS.iter().any(|(p, _, _)| *p == name),
                "static/{name} isn't in ASSETS"
            );
        }
    }
}
