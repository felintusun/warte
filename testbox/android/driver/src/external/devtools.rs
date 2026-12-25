//! What the Chrome DevTools protocol carries, as far as the driver uses it: evaluating a script
//! in a page, and the list of pages (`/json/list`).

use serde::{Deserialize, Serialize};

#[derive(Serialize)]
pub(crate) struct Call<'a> {
    pub(crate) id: u64,
    pub(crate) method: Method,
    pub(crate) params: Params<'a>,
}

#[derive(Serialize)]
pub(crate) enum Method {
    #[serde(rename = "Runtime.evaluate")]
    Evaluate,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct Params<'a> {
    pub(crate) expression: &'a str,
    pub(crate) await_promise: bool,
    pub(crate) return_by_value: bool,
}

/// An answer to a call, or an event (which has no `id`).
#[derive(Deserialize)]
pub(crate) struct Reply {
    pub(crate) id: Option<u64>,
    pub(crate) result: Option<Evaluated>,
    pub(crate) error: Option<Refusal>,
}

#[derive(Deserialize)]
pub(crate) struct Refusal {
    pub(crate) message: String,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct Evaluated {
    pub(crate) result: RemoteObject,
    pub(crate) exception_details: Option<Thrown>,
}

#[derive(Deserialize)]
pub(crate) struct RemoteObject {
    pub(crate) value: Option<serde_json::Value>,
    pub(crate) description: Option<String>,
}

#[derive(Deserialize)]
pub(crate) struct Thrown {
    pub(crate) text: String,
    pub(crate) exception: Option<RemoteObject>,
}

/// One of the pages `/json/list` names.
#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct Target {
    #[serde(rename = "type")]
    pub(crate) kind: String,
    pub(crate) web_socket_debugger_url: Option<String>,
}
