//! The free-model source: a report that free-model-check writes, read as untrusted data.
//!
//! The file says which free models exist, how they score and whether they answered lately.
//! Only the fields below are read, only routes of the builder's provider are kept, and an id
//! is kept only when it has the plain form of that provider's free models. No other text of the file goes anywhere:
//! what is left out is counted, not quoted. Whether a model is really free is never read
//! from here (see [`crate::provider::Prices`]).

use std::collections::BTreeMap;
use std::io::Read;
use std::path::Path;

use serde::{Deserialize, Serialize};
use serde_json::Value;
use sha2::{Digest, Sha256};
use time::OffsetDateTime;
use time::format_description::well_known::Rfc3339;

use crate::provider::Provider;

const SCHEMA_VERSION: u64 = 2;
const MAX_BYTES: u64 = 4 << 20;
/// A provider has a few dozen free models. A report with far more is not believed.
const MAX_MODELS: usize = 200;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Lane {
    Ranked,
    Unscored,
}

/// What the last probe of a route found.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum State {
    Ok,
    Quota,
    Transient,
    Auth,
    Gone,
    Unsupported,
    /// Not probed yet.
    Unprobed,
    /// A state this reader does not know.
    Other,
}

/// One score, in thousandths and rounded down: a float might not come back from the ledger
/// as the same bytes. The order puts any score above none.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Score {
    Missing,
    Malformed,
    Thousandths(i64),
}

/// Who measured an unranked model's coding score.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Provenance {
    LlmStats,
    Missing,
    Unknown,
}

/// What the report says about one model of the provider. Times are Unix seconds.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Listed {
    pub lane: Lane,
    pub intelligence: Score,
    pub coding: Score,
    pub agentic: Score,
    pub specialized_source: Provenance,
    pub agent_ready: bool,
    pub state: State,
    pub last_probed: Option<i64>,
    pub last_ok: Option<i64>,
    /// False when the report says nobody vouched that the route is not billed.
    pub attested: bool,
}

/// The report, normalised.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Report {
    /// Why the report cannot be used at all, as a code.
    pub problem: Option<String>,
    pub sha256: Option<String>,
    pub generated: Option<i64>,
    pub catalogue_generated: Option<i64>,
    /// How many routes were left out, by reason.
    pub skipped: BTreeMap<String, u32>,
    /// By model id. The selection stores these with its candidates.
    #[serde(skip)]
    pub models: BTreeMap<String, Listed>,
}

impl Report {
    pub fn unusable(problem: &str) -> Self {
        Self {
            problem: Some(problem.to_owned()),
            ..Self::default()
        }
    }
}

/// Whether the ledger takes `name`, alone and in a decision's action. It refuses text that
/// looks like a credential, and a model's name can.
pub fn storable(name: &str) -> bool {
    let action = format!("select:{name}#{}", "0".repeat(64));
    ledger::redact::find(name).is_none() && ledger::redact::find(&action).is_none()
}

/// Reads what the report at `path` says about the models of `provider`, which the report
/// calls `route`. A report that cannot be used says why in `problem`.
pub fn read(path: Option<&Path>, route: &str, provider: &Provider) -> Report {
    let Some(path) = path else {
        return Report::unusable("not_configured");
    };
    // Checked first: opening a pipe would wait for a writer.
    if !std::fs::metadata(path).is_ok_and(|m| m.is_file()) {
        return Report::unusable("unreadable");
    }
    let mut bytes = Vec::new();
    let read =
        std::fs::File::open(path).and_then(|file| file.take(MAX_BYTES + 1).read_to_end(&mut bytes));
    if read.is_err() {
        return Report::unusable("unreadable");
    }
    if bytes.len() as u64 > MAX_BYTES {
        return Report::unusable("too_large");
    }
    normalise(&bytes, route, provider)
}

fn normalise(bytes: &[u8], route_name: &str, provider: &Provider) -> Report {
    let Ok(doc) = serde_json::from_slice::<Value>(bytes) else {
        return Report::unusable("malformed");
    };
    if doc["schema_version"].as_u64() != Some(SCHEMA_VERSION) {
        return Report::unusable("wrong_schema");
    }
    let (Some(generated), Some(catalogue_generated), Some(models)) = (
        doc["generated_unix"].as_i64(),
        doc["catalogue_generated_unix"].as_i64(),
        doc["models"].as_array(),
    ) else {
        return Report::unusable("malformed");
    };
    let mut skipped = BTreeMap::new();
    let mut skip = |why: &str| *skipped.entry(why.to_owned()).or_insert(0) += 1;
    // `None` once two rows disagree about the same route.
    let mut found: BTreeMap<String, Option<Listed>> = BTreeMap::new();
    for model in models {
        for route in model["routes"].as_array().into_iter().flatten() {
            if route["provider"] != route_name {
                skip("other_provider");
                continue;
            }
            let id = route["route_model"].as_str();
            let Some(id) = id.filter(|id| provider.is_free_id(id)) else {
                skip("bad_id");
                continue;
            };
            if !storable(id) {
                skip("credential_like");
                continue;
            }
            let Some(listed) = listed(model, route) else {
                skip("malformed");
                continue;
            };
            found
                .entry(id.to_owned())
                .and_modify(|known| {
                    if known.as_ref() != Some(&listed) {
                        *known = None;
                    }
                })
                .or_insert(Some(listed));
        }
    }
    if found.len() > MAX_MODELS {
        return Report::unusable("too_many_models");
    }
    let mut kept = BTreeMap::new();
    for (id, listed) in found {
        match listed {
            Some(listed) => {
                kept.insert(id, listed);
            }
            None => skip("conflicting"),
        }
    }
    Report {
        problem: None,
        sha256: Some(format!("{:x}", Sha256::digest(bytes))),
        generated: Some(generated),
        catalogue_generated: Some(catalogue_generated),
        skipped,
        models: kept,
    }
}

fn listed(model: &Value, route: &Value) -> Option<Listed> {
    let lane = match model["lane"].as_str()? {
        "ranked" => Lane::Ranked,
        "unscored" | "unproven" => Lane::Unscored,
        _ => return None,
    };
    let state = match route["state"].as_str()? {
        "ok" => State::Ok,
        "quota" => State::Quota,
        "transient" => State::Transient,
        "auth" => State::Auth,
        "gone" => State::Gone,
        "unsupported" => State::Unsupported,
        "unprobed" => State::Unprobed,
        _ => State::Other,
    };
    let score = |key: &str| match &model[key] {
        Value::Null => Score::Missing,
        value => match value.as_f64().filter(|s| s.abs() <= 1e6) {
            Some(score) => Score::Thousandths((score * 1000.0).floor() as i64),
            None => Score::Malformed,
        },
    };
    let intelligence = score("intelligence");
    // Ranked by nothing, it would skip the coding floor.
    if lane == Lane::Ranked && !matches!(intelligence, Score::Thousandths(_)) {
        return None;
    }
    let time = |key: &str| {
        let at = OffsetDateTime::parse(route[key].as_str()?, &Rfc3339).ok()?;
        Some(at.unix_timestamp())
    };
    Some(Listed {
        lane,
        intelligence,
        coding: score("coding"),
        agentic: score("agentic"),
        specialized_source: match &model["specialized_source"] {
            Value::Null => Provenance::Missing,
            value if value == "llm-stats" => Provenance::LlmStats,
            _ => Provenance::Unknown,
        },
        agent_ready: model["agent_ready"] == true,
        state,
        last_probed: time("last_probed"),
        last_ok: time("last_ok"),
        attested: route["attested"] != false,
    })
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;
    use crate::provider::provider;

    const SAMPLE: &[u8] = include_bytes!("../tests/fixtures/free_models_junior_v2.json");

    fn sample() -> Value {
        serde_json::from_slice(SAMPLE).unwrap()
    }

    fn normalise(bytes: &[u8]) -> Report {
        super::normalise(bytes, "openrouter", &provider("openrouter").unwrap())
    }

    fn read_doc(doc: &Value) -> Report {
        normalise(doc.to_string().as_bytes())
    }

    /// The sample is the producer's own output, byte for byte the one in its repository.
    #[test]
    fn the_shared_sample_gives_its_openrouter_models() {
        let report = normalise(SAMPLE);
        assert_eq!(report.problem, None);
        assert_eq!(report.generated, Some(1_798_061_447));
        assert_eq!(report.catalogue_generated, Some(1_798_052_675));
        let ids: Vec<_> = report.models.keys().map(String::as_str).collect();
        assert_eq!(
            ids,
            [
                "google/gemma-4-26b-a4b-it:free",
                "nvidia/nemotron-3-ultra-550b-a55b:free",
                "nvidia/nemotron-3.5-lightning:free",
                "recursive/flint-v1.1:free",
                "z-ai/glm-5.3:free",
            ]
        );
        let nemotron = &report.models["nvidia/nemotron-3-ultra-550b-a55b:free"];
        assert_eq!(nemotron.lane, Lane::Unscored);
        assert_eq!(nemotron.state, State::Ok);
        assert_eq!(nemotron.last_ok, nemotron.last_probed);
        assert!(nemotron.agent_ready && nemotron.attested);
        assert_eq!(nemotron.coding, Score::Thousandths(17_880));
        assert_eq!(nemotron.specialized_source, Provenance::LlmStats);
        let unmeasured = &report.models["nvidia/nemotron-3.5-lightning:free"];
        assert_eq!(unmeasured.coding, Score::Missing);
        assert_eq!(unmeasured.specialized_source, Provenance::Missing);
        assert_eq!(
            report.skipped,
            BTreeMap::from([("bad_id".to_owned(), 1), ("other_provider".to_owned(), 2)])
        );
    }

    /// Rounded down, so a score just under a floor never reaches it.
    #[test]
    fn scores_and_their_source_are_read_strictly() {
        let id = "nvidia/nemotron-3-ultra-550b-a55b:free";
        for (value, score) in [
            (json!(25), Score::Thousandths(25_000)),
            (json!(24.99999), Score::Thousandths(24_999)),
            (json!(-3.5), Score::Thousandths(-3_500)),
            (json!("25"), Score::Malformed),
            (json!(1e300), Score::Malformed),
            (json!(null), Score::Missing),
        ] {
            let mut doc = sample();
            doc["models"][2]["coding"] = value;
            assert_eq!(read_doc(&doc).models[id].coding, score);
        }
        for (value, source) in [
            (json!("llm-stats"), Provenance::LlmStats),
            (json!("a blog"), Provenance::Unknown),
            (json!(1), Provenance::Unknown),
            (json!(null), Provenance::Missing),
        ] {
            let mut doc = sample();
            doc["models"][2]["specialized_source"] = value;
            assert_eq!(read_doc(&doc).models[id].specialized_source, source);
        }
    }

    #[test]
    fn only_plain_free_ids_are_kept() {
        let is_free_id = |id: &str| provider("openrouter").unwrap().is_free_id(id);
        for good in ["z-ai/glm-5.3:free", "a/b_c.d-1:free"] {
            assert!(is_free_id(good), "{good}");
        }
        let long = format!("a/{}:free", "b".repeat(200));
        for bad in [
            "z-ai/glm-5.3",
            "~z-ai/glm-latest:free",
            "openrouter/free:free",
            "a/b/c:free",
            "/b:free",
            "a/:free",
            "A/b:free",
            "a/b;rm:free",
            "a/b\n:free",
            "a/b:free ",
            "a/b:nitro:free",
            &long,
        ] {
            assert!(!is_free_id(bad), "{bad:?}");
        }
    }

    #[test]
    fn rows_that_disagree_drop_the_route_and_equal_ones_do_not() {
        let mut doc = sample();
        let again = doc["models"][2].clone();
        doc["models"].as_array_mut().unwrap().push(again);
        assert_eq!(read_doc(&doc).models, normalise(SAMPLE).models);
        let last = doc["models"].as_array_mut().unwrap().last_mut().unwrap();
        last["routes"][0]["state"] = json!("quota");
        let report = read_doc(&doc);
        assert!(
            !report
                .models
                .contains_key("nvidia/nemotron-3-ultra-550b-a55b:free")
        );
        assert_eq!(report.skipped["conflicting"], 1);
    }

    /// The ledger would refuse the whole snapshot for one such name, so it never gets there.
    #[test]
    fn a_name_like_a_credential_is_counted_and_not_kept() {
        for id in [
            "vendor/sk-abcdefghijklmnopqrst-20b:free",
            "vendor/api-key:free",
        ] {
            let mut doc = sample();
            doc["models"][2]["routes"][0]["route_model"] = json!(id);
            let report = read_doc(&doc);
            assert_eq!(report.models.len(), 4, "{id}");
            assert_eq!(report.skipped["credential_like"], 1, "{id}");
        }
    }

    #[test]
    fn a_row_of_the_wrong_shape_is_left_out_alone() {
        // The last one has no intelligence score: as ranked it would skip the coding floor.
        for (at, value) in [
            ("lane", json!("best")),
            ("lane", json!(7)),
            ("lane", json!("ranked")),
        ] {
            let mut doc = sample();
            doc["models"][2][at] = value;
            let report = read_doc(&doc);
            assert_eq!(report.models.len(), 4);
            assert_eq!(report.skipped["malformed"], 1);
        }
    }

    #[test]
    fn an_unusable_report_says_why() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("report.json");
        let read =
            |path: Option<&Path>| super::read(path, "openrouter", &provider("openrouter").unwrap());
        let problem = |path: &Path| read(Some(path)).problem.unwrap();
        assert_eq!(read(None).problem.unwrap(), "not_configured");
        assert_eq!(problem(&path), "unreadable");
        assert_eq!(problem(dir.path()), "unreadable");
        let with = |bytes: &[u8]| {
            std::fs::write(&path, bytes).unwrap();
            problem(&path)
        };
        let mut large = SAMPLE.to_vec();
        large.resize(MAX_BYTES as usize + 1, b' ');
        assert_eq!(with(&large), "too_large");
        assert_eq!(with(b"{"), "malformed");
        assert_eq!(with(b"[]"), "wrong_schema");
        let mut doc = sample();
        doc["schema_version"] = json!(3);
        assert_eq!(with(doc.to_string().as_bytes()), "wrong_schema");
        let mut doc = sample();
        doc["generated_unix"] = json!("now");
        assert_eq!(with(doc.to_string().as_bytes()), "malformed");
        let mut doc = sample();
        let row = doc["models"][2].clone();
        let rows = (0..=MAX_MODELS).map(|n| {
            let mut row = row.clone();
            row["routes"][0]["route_model"] = json!(format!("v/m{n}:free"));
            row
        });
        doc["models"] = rows.collect();
        assert_eq!(with(doc.to_string().as_bytes()), "too_many_models");
    }
}
