use agent_supervisor_collect::github::{DigestError, RawGraphqlResponse};
use serde_json::{Value, json};

pub(crate) fn response(body: &str, name: &str) -> Result<RawGraphqlResponse, DigestError> {
    let fixture: Value = serde_json::from_str(body).map_err(|error| DigestError::InvalidJson {
        message: error.to_string(),
    })?;
    let alias = match name {
        "service" => "r0",
        "docs" => "r1",
        _ => {
            return Err(DigestError::InvalidConfig {
                reason: "unknown fixture repository",
            });
        }
    };
    let mut errors = Vec::new();
    for error in fixture
        .get("errors")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
    {
        if error.pointer("/path/0").and_then(Value::as_str) == Some(alias) {
            let mut mapped = error.clone();
            if let Some(first) = mapped.pointer_mut("/path/0") {
                *first = json!("r0");
            }
            errors.push(mapped);
        }
    }
    let data = fixture.get("data").ok_or(DigestError::InvalidConfig {
        reason: "missing fixture data",
    })?;
    Ok(RawGraphqlResponse {
        status_code: 200,
        body:
            json!({"data":{"rateLimit":data.get("rateLimit"),"r0":data.get(alias)},"errors":errors})
                .to_string(),
    })
}
