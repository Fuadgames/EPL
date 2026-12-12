use axum::http::HeaderMap;
use percent_encoding::{utf8_percent_encode, NON_ALPHANUMERIC};
use serde_json::{json, Map, Value};

pub fn get_bearer_token(headers: &HeaderMap) -> Option<String> {
    let raw = headers.get("authorization")?.to_str().ok()?;
    let lower = raw.get(..7)?.to_ascii_lowercase();
    if lower == "bearer " {
        let tok = raw[7..].trim();
        if !tok.is_empty() {
            return Some(tok.to_string());
        }
    }
    None
}

fn encode_segment(s: &str) -> String {
    utf8_percent_encode(s, NON_ALPHANUMERIC).to_string()
}

pub fn to_firestore_value(val: &Value) -> Value {
    match val {
        Value::Null => json!({ "nullValue": Value::Null }),
        Value::Bool(b) => json!({ "booleanValue": b }),
        Value::Number(n) => {
            if let Some(i) = n.as_i64() {
                json!({ "integerValue": i.to_string() })
            } else if let Some(u) = n.as_u64() {
                json!({ "integerValue": u.to_string() })
            } else if let Some(f) = n.as_f64() {
                json!({ "doubleValue": f })
            } else {
                json!({ "stringValue": n.to_string() })
            }
        }
        Value::String(s) => json!({ "stringValue": s }),
        Value::Array(arr) => {
            let values: Vec<Value> = arr.iter().map(to_firestore_value).collect();
            json!({ "arrayValue": { "values": values } })
        }
        Value::Object(map) => {
            let mut fields = Map::new();
            for (k, v) in map {
                fields.insert(k.clone(), to_firestore_value(v));
            }
            json!({ "mapValue": { "fields": fields } })
        }
    }
}

pub fn from_firestore_value(v: &Value) -> Value {
    let Some(obj) = v.as_object() else {
        return Value::Null;
    };
    if obj.contains_key("nullValue") {
        return Value::Null;
    }
    if let Some(b) = obj.get("booleanValue").and_then(|x| x.as_bool()) {
        return Value::Bool(b);
    }
    if let Some(iv) = obj.get("integerValue") {
        if let Some(s) = iv.as_str() {
            if let Ok(i) = s.parse::<i64>() {
                return json!(i);
            }
            if let Ok(f) = s.parse::<f64>() {
                return json!(f);
            }
        } else if let Some(i) = iv.as_i64() {
            return json!(i);
        }
    }
    if let Some(dv) = obj.get("doubleValue") {
        if let Some(f) = dv.as_f64() {
            return json!(f);
        }
        if let Some(s) = dv.as_str() {
            if let Ok(f) = s.parse::<f64>() {
                return json!(f);
            }
        }
    }
    if let Some(sv) = obj.get("stringValue").and_then(|x| x.as_str()) {
        return Value::String(sv.to_string());
    }
    if let Some(tv) = obj.get("timestampValue").and_then(|x| x.as_str()) {
        return Value::String(tv.to_string());
    }
    if let Some(arr) = obj.get("arrayValue").and_then(|x| x.as_object()) {
        let vals = arr
            .get("values")
            .and_then(|x| x.as_array())
            .map(|a| a.iter().map(from_firestore_value).collect())
            .unwrap_or_default();
        return Value::Array(vals);
    }
    if let Some(map_obj) = obj.get("mapValue").and_then(|x| x.as_object()) {
        let mut out = Map::new();
        if let Some(fields) = map_obj.get("fields").and_then(|x| x.as_object()) {
            for (k, fv) in fields {
                out.insert(k.clone(), from_firestore_value(fv));
            }
        }
        return Value::Object(out);
    }
    Value::Null
}

fn decode_document(doc: &Value, fallback_id: Option<&str>) -> Map<String, Value> {
    let doc_id = doc
        .get("name")
        .and_then(|n| n.as_str())
        .and_then(|n| n.rsplit('/').next())
        .map(ToString::to_string)
        .or_else(|| fallback_id.map(ToString::to_string))
        .unwrap_or_default();

    let mut out = Map::new();
    if let Some(fields) = doc.get("fields").and_then(|f| f.as_object()) {
        for (k, fv) in fields {
            out.insert(k.clone(), from_firestore_value(fv));
        }
    }
    if !doc_id.is_empty() {
        out.insert("id".to_string(), Value::String(doc_id));
    }
    out
}

fn format_field_path(k: &str) -> String {
    if k.chars().all(|c| c.is_ascii_alphanumeric() || c == '_') && !k.is_empty() {
        k.to_string()
    } else {
        let escaped = k.replace('\\', "\\\\").replace('`', "\\`");
        format!("`{escaped}`")
    }
}

pub async fn firestore_get(
    http: &reqwest::Client,
    base_url: Option<&str>,
    col: &str,
    doc_id: &str,
    token: Option<&str>,
) -> Result<Option<Map<String, Value>>, String> {
    let Some(base) = base_url else {
        return Ok(None);
    };
    let url = format!("{base}/{}/{}", encode_segment(col), encode_segment(doc_id));
    let mut req = http.get(url);
    if let Some(tok) = token {
        req = req.bearer_auth(tok);
    }
    let res = req.send().await.map_err(|e| e.to_string())?;
    if res.status().as_u16() == 404 {
        return Ok(None);
    }
    if !res.status().is_success() {
        let status = res.status().as_u16();
        let text = res.text().await.unwrap_or_default();
        return Err(format!("Firestore REST GET {col}/{doc_id} failed ({status}): {text}"));
    }
    let json: Value = res.json().await.map_err(|e| e.to_string())?;
    Ok(Some(decode_document(&json, Some(doc_id))))
}

pub async fn firestore_patch(
    http: &reqwest::Client,
    base_url: Option<&str>,
    col: &str,
    doc_id: &str,
    data: &Map<String, Value>,
    token: &str,
) -> Result<(), String> {
    if data.is_empty() {
        return Ok(());
    }
    let base = base_url.ok_or_else(|| "Firestore config missing".to_string())?;
    let mut fields = Map::new();
    let mut mask_params = Vec::new();
    for (k, v) in data {
        fields.insert(k.clone(), to_firestore_value(v));
        let fp = format_field_path(k);
        mask_params.push(format!("updateMask.fieldPaths={}", encode_segment(&fp)));
    }
    let url = format!(
        "{base}/{}/{}?{}",
        encode_segment(col),
        encode_segment(doc_id),
        mask_params.join("&")
    );
    let res = http
        .patch(url)
        .bearer_auth(token)
        .json(&json!({ "fields": fields }))
        .send()
        .await
        .map_err(|e| e.to_string())?;
    if !res.status().is_success() {
        let status = res.status().as_u16();
        let text = res.text().await.unwrap_or_default();
        return Err(format!("Firestore REST PATCH {col}/{doc_id} failed ({status}): {text}"));
    }
    Ok(())
}

pub async fn firestore_delete(
    http: &reqwest::Client,
    base_url: Option<&str>,
    col: &str,
    doc_id: &str,
    token: &str,
) -> Result<(), String> {
    let base = base_url.ok_or_else(|| "Firestore config missing".to_string())?;
    let url = format!("{base}/{}/{}", encode_segment(col), encode_segment(doc_id));
    let res = http
        .delete(url)
        .bearer_auth(token)
        .send()
        .await
        .map_err(|e| e.to_string())?;
    if res.status().as_u16() == 404 {
        return Ok(());
    }
    if !res.status().is_success() {
        let status = res.status().as_u16();
        let text = res.text().await.unwrap_or_default();
        return Err(format!("Firestore REST DELETE {col}/{doc_id} failed ({status}): {text}"));
    }
    Ok(())
}

pub async fn firestore_list(
    http: &reqwest::Client,
    base_url: Option<&str>,
    col: &str,
    token: Option<&str>,
    page_size: u32,
) -> Result<Vec<Map<String, Value>>, String> {
    let base = base_url.ok_or_else(|| "Firestore config missing".to_string())?;
    let mut all_docs = Vec::new();
    let mut next_token: Option<String> = None;

    for _page in 0..5 {
        let mut url = format!("{base}/{}?pageSize={page_size}", encode_segment(col));
        if let Some(ref pt) = next_token {
            url.push_str("&pageToken=");
            url.push_str(&encode_segment(pt));
        }
        let mut req = http.get(url);
        if let Some(tok) = token {
            req = req.bearer_auth(tok);
        }
        let res = req.send().await.map_err(|e| e.to_string())?;
        if !res.status().is_success() {
            let status = res.status().as_u16();
            let text = res.text().await.unwrap_or_default();
            return Err(format!("Firestore REST LIST {col} failed ({status}): {text}"));
        }
        let json: Value = res.json().await.map_err(|e| e.to_string())?;
        if let Some(docs) = json.get("documents").and_then(|d| d.as_array()) {
            for d in docs {
                all_docs.push(decode_document(d, None));
            }
        }
        next_token = json
            .get("nextPageToken")
            .and_then(|v| v.as_str())
            .filter(|s| !s.is_empty())
            .map(ToString::to_string);
        if next_token.is_none() {
            break;
        }
    }
    Ok(all_docs)
}
