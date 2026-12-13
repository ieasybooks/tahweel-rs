use wiremock::Request;

pub(crate) fn leftover(request: &Request, id: &str) -> serde_json::Value {
    let query = request
        .url
        .query_pairs()
        .find(|(key, _)| key == "q")
        .unwrap()
        .1;
    let owner = query
        .split_once("key='tahweelOwner' and value='")
        .unwrap()
        .1
        .split_once('\'')
        .unwrap()
        .0;
    serde_json::json!({"id":id, "appProperties":{"tahweel":"ocr", "tahweelOwner":owner}})
}
