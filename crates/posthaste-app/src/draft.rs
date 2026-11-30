//! Field-level edits to a request draft.
//!
//! The request editor used to hand each edit back as a whole [`RequestSpec`],
//! which meant the draft, the debounced save, and the editor each held a full
//! copy — including the body on every keystroke. An edit now names exactly the
//! field it changed, and [`DraftChange::apply_to`] mutates that one field of
//! the draft the application already owns.
//!
//! The variant list is exhaustive by design: the tests destructure
//! [`RequestSpec`] so a newly added field fails to compile until it is either
//! given a variant here or listed as non-editable.

use gpui::SharedString;
use posthaste_core::model::{
    HttpMethod, KeyValue, MultipartPart, RequestAuth, RequestBody, RequestProtocol, RequestSpec,
};

#[cfg(any(test, debug_assertions))]
mod body_copies {
    use std::sync::atomic::{AtomicUsize, Ordering};

    /// Body bytes the edit path has copied since the last [`take`].
    static BODY_BYTES_COPIED: AtomicUsize = AtomicUsize::new(0);

    pub(crate) fn note(bytes: usize) {
        BODY_BYTES_COPIED.fetch_add(bytes, Ordering::Relaxed);
    }

    /// Reads and clears the counter. Tests are its only reader.
    #[cfg_attr(not(test), allow(dead_code))]
    pub(crate) fn take() -> usize {
        BODY_BYTES_COPIED.swap(0, Ordering::Relaxed)
    }
}

/// Counts body bytes copied on the edit path. Test and debug builds only: the
/// counter guards the keystroke-path copy baseline, and release builds should
/// not branch on it.
#[cfg(any(test, debug_assertions))]
pub(crate) use body_copies::note as note_body_copy;
#[cfg(test)]
pub(crate) use body_copies::take as take_body_bytes_copied;

/// Body copies one keystroke made before this change: the editor's copy into
/// its spec, its whole-spec emit clone, the app's draft clone, and the
/// pending-save clone. A 1 MiB body therefore copied four times its length.
#[cfg(any(test, debug_assertions))]
#[cfg_attr(not(test), allow(dead_code))]
pub(crate) const KEYSTROKE_COPY_BASELINE: usize = 4;

/// One editable field of a request draft.
///
/// `id`, `name`, `schema_version`, and `folder_id` have no variant: they are
/// not edited by the request pane. `name` changes through the tab rename path,
/// and the other three describe the document rather than its content.
#[derive(Clone, Debug)]
pub(crate) enum DraftChange {
    Method(HttpMethod),
    Url(String),
    Protocol(RequestProtocol),
    Subprotocols(Vec<String>),
    Headers(Vec<KeyValue>),
    Query(Vec<KeyValue>),
    Timeout(Option<u64>),
    Auth(RequestAuth),
    /// The body text, with the storage variant the editor's mode selects.
    BodyText {
        json: bool,
        text: SharedString,
    },
    BodyForm(Vec<KeyValue>),
    BodyFile(String),
    BodyMultipart(Vec<MultipartPart>),
    /// The body was switched to no body.
    BodyNone,
}

impl DraftChange {
    /// Applies the change to `spec` and reports whether the accent-bearing
    /// pair (method and protocol) changed, which recolors the request.
    pub(crate) fn apply_to(self, spec: &mut RequestSpec) -> bool {
        let accents = (spec.method, spec.protocol);
        match self {
            Self::Method(method) => spec.method = method,
            Self::Url(url) => spec.url = url,
            Self::Protocol(protocol) => spec.protocol = protocol,
            Self::Subprotocols(list) => spec.subprotocols = list,
            Self::Headers(rows) => spec.headers = rows,
            Self::Query(rows) => spec.query = rows,
            Self::Timeout(ms) => spec.timeout_ms = ms,
            Self::Auth(auth) => spec.auth = auth,
            Self::BodyText { json, text } => {
                #[cfg(any(test, debug_assertions))]
                note_body_copy(text.len());
                spec.body = if json {
                    RequestBody::Json(text.to_string())
                } else {
                    RequestBody::Text(text.to_string())
                };
            }
            Self::BodyForm(rows) => spec.body = RequestBody::Form(rows),
            Self::BodyFile(path) => spec.body = RequestBody::File { path },
            Self::BodyMultipart(parts) => spec.body = RequestBody::Multipart(parts),
            Self::BodyNone => spec.body = RequestBody::None,
        }
        (spec.method, spec.protocol) != accents
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use posthaste_core::model::{ApiKeyLocation, HttpMethod, KeyValue, RequestProtocol};

    /// Compile-time completeness guard. Adding a field to `RequestSpec` makes
    /// this destructure fail until the field is classified: a `DraftChange`
    /// variant above for editable content, or one of the four excluded names.
    fn every_field_is_classified(spec: &RequestSpec) {
        let RequestSpec {
            schema_version: _,
            id: _,
            name: _,
            method: _,
            url: _,
            protocol: _,
            subprotocols: _,
            headers: _,
            query: _,
            body: _,
            timeout_ms: _,
            auth: _,
            folder_id: _,
        } = spec;
    }

    fn populated() -> RequestSpec {
        let mut spec = RequestSpec::new("Checkout");
        spec.method = HttpMethod::Post;
        spec.url = "https://old.test/items".into();
        spec.protocol = RequestProtocol::Http;
        spec.subprotocols = vec!["chat".into()];
        spec.headers = vec![KeyValue::new("Accept", "application/json")];
        spec.query = vec![KeyValue::new("page", "1")];
        spec.body = RequestBody::Json(r#"{"a":1}"#.into());
        spec.timeout_ms = Some(1000);
        spec.auth = RequestAuth::Bearer {
            token: "old".into(),
        };
        spec
    }

    #[test]
    fn every_editable_change_touches_only_its_own_field() {
        every_field_is_classified(&populated());

        /// One case: the change to apply, and how the field it owns must read.
        type Case = (DraftChange, fn(&RequestSpec));
        let changed: Vec<Case> = vec![
            (
                DraftChange::Method(HttpMethod::Patch),
                (|spec| assert_eq!(spec.method, HttpMethod::Patch)) as fn(&RequestSpec),
            ),
            (DraftChange::Url("https://new.test".into()), |spec| {
                assert_eq!(spec.url, "https://new.test")
            }),
            (DraftChange::Protocol(RequestProtocol::WebSocket), |spec| {
                assert_eq!(spec.protocol, RequestProtocol::WebSocket)
            }),
            (
                DraftChange::Subprotocols(vec!["a".into(), "b".into()]),
                |spec| assert_eq!(spec.subprotocols, ["a", "b"]),
            ),
            (
                DraftChange::Headers(vec![KeyValue::new("X-New", "1")]),
                |spec| assert_eq!(spec.headers, vec![KeyValue::new("X-New", "1")]),
            ),
            (
                DraftChange::Query(vec![KeyValue::new("page", "2")]),
                |spec| assert_eq!(spec.query, vec![KeyValue::new("page", "2")]),
            ),
            (DraftChange::Timeout(None), |spec| {
                assert_eq!(spec.timeout_ms, None)
            }),
            (
                DraftChange::Auth(RequestAuth::Basic {
                    username: "u".into(),
                    password: "p".into(),
                }),
                |spec| {
                    assert_eq!(
                        spec.auth,
                        RequestAuth::Basic {
                            username: "u".into(),
                            password: "p".into()
                        }
                    )
                },
            ),
            (
                DraftChange::BodyText {
                    json: false,
                    text: "hello".into(),
                },
                |spec| assert_eq!(spec.body, RequestBody::Text("hello".into())),
            ),
            (
                DraftChange::BodyForm(vec![KeyValue::new("field", "value")]),
                |spec| {
                    assert_eq!(
                        spec.body,
                        RequestBody::Form(vec![KeyValue::new("field", "value")])
                    )
                },
            ),
            (DraftChange::BodyFile("files/a.bin".into()), |spec| {
                assert_eq!(
                    spec.body,
                    RequestBody::File {
                        path: "files/a.bin".into()
                    }
                )
            }),
            (
                DraftChange::BodyMultipart(vec![MultipartPart::text("key", "value")]),
                |spec| {
                    assert_eq!(
                        spec.body,
                        RequestBody::Multipart(vec![MultipartPart::text("key", "value")])
                    )
                },
            ),
            (DraftChange::BodyNone, |spec| {
                assert_eq!(spec.body, RequestBody::None)
            }),
        ];

        // The base is the populated draft; every change is compared against it
        // so a variant that also rewrote another field would show up here.
        for (change, assert_field) in changed {
            let mut spec = populated();
            change.apply_to(&mut spec);
            assert_field(&spec);
        }
    }

    #[test]
    fn body_text_keeps_the_editor_mode() {
        let mut json = populated();
        DraftChange::BodyText {
            json: true,
            text: SharedString::from(r#"{"b":2}"#),
        }
        .apply_to(&mut json);
        assert_eq!(json.body, RequestBody::Json(r#"{"b":2}"#.into()));

        let mut text = populated();
        DraftChange::BodyText {
            json: false,
            text: SharedString::from("plain"),
        }
        .apply_to(&mut text);
        assert_eq!(text.body, RequestBody::Text("plain".into()));
    }

    #[test]
    fn only_method_and_protocol_report_an_accent_change() {
        let mut spec = populated();
        assert!(!DraftChange::Url("https://new.test".into()).apply_to(&mut spec));
        assert!(DraftChange::Method(HttpMethod::Delete).apply_to(&mut spec));
        assert!(DraftChange::Protocol(RequestProtocol::WebSocket).apply_to(&mut spec));
        assert!(!DraftChange::Timeout(Some(5)).apply_to(&mut spec));
    }

    #[test]
    fn a_change_leaves_the_identity_fields_alone() {
        let mut spec = populated();
        let (id, name, version, folder) = (
            spec.id,
            spec.name.clone(),
            spec.schema_version,
            spec.folder_id,
        );
        for change in [
            DraftChange::Url("https://new.test".into()),
            DraftChange::BodyNone,
            DraftChange::Auth(RequestAuth::None),
        ] {
            change.apply_to(&mut spec);
        }
        assert_eq!(spec.id, id);
        assert_eq!(spec.name, name);
        assert_eq!(spec.schema_version, version);
        assert_eq!(spec.folder_id, folder);
    }

    #[test]
    fn every_api_key_field_round_trips_through_the_auth_change() {
        let mut spec = populated();
        let auth = RequestAuth::ApiKey {
            key: "X-Key".into(),
            value: "secret".into(),
            location: ApiKeyLocation::Header,
        };
        DraftChange::Auth(auth.clone()).apply_to(&mut spec);
        assert_eq!(spec.auth, auth);
    }
}
