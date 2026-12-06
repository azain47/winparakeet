//! The Hugging Face Hub as a source of models beyond the built-in list:
//! searching it, listing a repository's GGUF files, and reading a file's
//! header before any of the file is downloaded.
//!
//! Only GGUF files converted for transcribe.cpp load here. The Hub mostly
//! holds speech models in other formats, so every search result says whether
//! it can run and, if not, why.

use std::collections::HashSet;
use std::time::Duration;

use anyhow::{anyhow, bail, Context, Result};
use reqwest::{header, Client, Response, StatusCode};
use serde::{Deserialize, Serialize};
use specta::Type;

use super::gguf_meta::GgufError;
use super::model_capabilities::{
    probe_header, CapabilityProbe, HEADER_PREFIX, KNOWN_ARCHES, MAX_HEADER_PREFIX,
};

const HUB: &str = "https://huggingface.co";
/// The `library_name` of repositories converted for the engine.
const ENGINE_LIBRARY: &str = "transcribe.cpp";
const SPEECH_RECOGNITION: &str = "automatic-speech-recognition";
const SEARCH_LIMIT: usize = 30;
const CONNECT_TIMEOUT: Duration = Duration::from_secs(10);
const TIMEOUT: Duration = Duration::from_secs(30);

/// Whether a repository's models can run here, from what the Hub says about
/// it. Ordered best first.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Type)]
#[serde(rename_all = "snake_case")]
pub enum HubFit {
    /// GGUF files made for transcribe.cpp, of an architecture this build
    /// runs. One for a newer engine than this build's may still not load:
    /// a download is loaded once to find out.
    Runs,
    /// GGUF files of an architecture this build runs, but made for another
    /// runtime: they may not load.
    Untested,
    /// GGUF files of an architecture this build doesn't run.
    OtherArchitecture,
    /// No GGUF files: the original PyTorch, ONNX or other weights.
    NotGguf,
}

/// A repository found by a search.
#[derive(Debug, Clone, PartialEq, Serialize, Type)]
pub struct HubModel {
    pub repo_id: String,
    pub downloads: u64,
    /// The runtime its files are made for, as the repository states it.
    pub library: Option<String>,
    /// The architecture of its GGUF files, when it has any.
    pub architecture: Option<String>,
    pub fit: HubFit,
}

/// A GGUF file of a repository.
#[derive(Debug, Clone, PartialEq, Serialize, Type)]
pub struct HubFile {
    pub filename: String,
    pub size_bytes: u64,
}

/// A repository's GGUF files at its current commit.
#[derive(Debug, Clone, Serialize, Type)]
pub struct HubRepo {
    pub repo_id: String,
    /// The commit the files were listed at: what a download is pinned to.
    pub revision: String,
    pub files: Vec<HubFile>,
}

#[derive(Deserialize)]
struct Listed {
    id: String,
    #[serde(default)]
    downloads: u64,
    pipeline_tag: Option<String>,
    library_name: Option<String>,
    gguf: Option<ListedGguf>,
}

#[derive(Deserialize)]
struct ListedGguf {
    architecture: Option<String>,
}

#[derive(Deserialize)]
struct Detail {
    sha: String,
    #[serde(default)]
    siblings: Vec<Sibling>,
}

#[derive(Deserialize)]
struct Sibling {
    rfilename: String,
    size: Option<u64>,
}

impl Listed {
    fn fit(&self) -> HubFit {
        let Some(gguf) = &self.gguf else {
            return HubFit::NotGguf;
        };
        match gguf.architecture.as_deref() {
            Some(arch) if KNOWN_ARCHES.contains(&arch) => {
                if self.library_name.as_deref() == Some(ENGINE_LIBRARY) {
                    HubFit::Runs
                } else {
                    HubFit::Untested
                }
            }
            _ => HubFit::OtherArchitecture,
        }
    }

    fn is_speech_recognition(&self) -> bool {
        self.pipeline_tag.as_deref() == Some(SPEECH_RECOGNITION)
    }
}

/// Repositories matching `query` (words, a repository id or its Hub URL):
/// the ones that can run first, then by downloads. Speech recognition
/// repositories that can't run are listed too, so a search for a model says
/// why it isn't offered rather than finding nothing.
pub async fn search(query: &str) -> Result<Vec<HubModel>> {
    let query = search_terms(query);
    if query.is_empty() {
        return Ok(Vec::new());
    }
    let client = client()?;
    // GGUF repositories don't always say what they are for, and speech
    // repositories mostly aren't GGUF: ask for both.
    let (ggufs, speech) = tokio::try_join!(
        list(&client, query, ("filter", "gguf")),
        list(&client, query, ("pipeline_tag", SPEECH_RECOGNITION)),
    )?;
    Ok(results(ggufs, speech))
}

fn results(ggufs: Vec<Listed>, speech: Vec<Listed>) -> Vec<HubModel> {
    let mut seen = HashSet::new();
    let mut models: Vec<HubModel> = ggufs
        .into_iter()
        // A GGUF that is neither tagged as speech nor of a speech
        // architecture is some other kind of model.
        .filter(|m| m.is_speech_recognition() || m.fit() <= HubFit::Untested)
        .chain(speech)
        .filter(|m| seen.insert(m.id.clone()))
        .map(|m| HubModel {
            fit: m.fit(),
            repo_id: m.id,
            downloads: m.downloads,
            library: m.library_name,
            architecture: m.gguf.and_then(|g| g.architecture),
        })
        .collect();
    models.sort_by(|a, b| a.fit.cmp(&b.fit).then(b.downloads.cmp(&a.downloads)));
    models.truncate(SEARCH_LIMIT);
    models
}

/// What to ask the Hub for: a Hub URL becomes its repository id.
fn search_terms(query: &str) -> &str {
    let query = query.trim();
    let Some(path) = ["https://", "http://"]
        .iter()
        .find_map(|scheme| query.strip_prefix(scheme))
        .and_then(|rest| {
            ["huggingface.co/", "hf.co/"]
                .iter()
                .find_map(|host| rest.strip_prefix(host))
        })
    else {
        return query;
    };
    // `org/name`, without `/tree/main` and the like.
    match path.match_indices('/').nth(1) {
        Some((end, _)) => &path[..end],
        None => path.trim_end_matches('/'),
    }
}

async fn list(client: &Client, query: &str, kind: (&str, &str)) -> Result<Vec<Listed>> {
    let limit = SEARCH_LIMIT.to_string();
    let response = client
        .get(format!("{HUB}/api/models"))
        .query(&[
            ("search", query),
            kind,
            ("sort", "downloads"),
            ("direction", "-1"),
            ("limit", &limit),
            ("expand[]", "gguf"),
            ("expand[]", "downloads"),
            ("expand[]", "pipeline_tag"),
            ("expand[]", "library_name"),
        ])
        .send()
        .await
        .context("Couldn't reach Hugging Face")?;
    Ok(answered(response)?.json().await?)
}

/// The GGUF files at the top level of `repo_id`, at its current commit.
pub async fn files(repo_id: &str) -> Result<HubRepo> {
    check_repo_id(repo_id)?;
    let response = client()?
        .get(format!("{HUB}/api/models/{repo_id}"))
        .query(&[("blobs", "true")])
        .send()
        .await
        .context("Couldn't reach Hugging Face")?;
    let detail: Detail = answered(response)?.json().await?;
    Ok(HubRepo {
        repo_id: repo_id.to_string(),
        revision: detail.sha,
        files: detail
            .siblings
            .into_iter()
            // Top level only: that is where a download is found again in the
            // cache.
            .filter(|file| file.rfilename.ends_with(".gguf") && !file.rfilename.contains('/'))
            .map(|file| HubFile {
                filename: file.rfilename,
                size_bytes: file.size.unwrap_or(0),
            })
            .collect(),
    })
}

/// What a GGUF file on the Hub is, from its header alone, and its size in
/// bytes. Reads only as much of the file as the header takes.
pub async fn probe(
    repo_id: &str,
    revision: &str,
    filename: &str,
) -> Result<(CapabilityProbe, u64)> {
    check_repo_id(repo_id)?;
    if !is_name(revision) || !is_name(filename) || !filename.ends_with(".gguf") {
        bail!("{} isn't a GGUF file of a repository", filename);
    }
    let client = client()?;
    let url = format!("{HUB}/{repo_id}/resolve/{revision}/{filename}");
    let mut bytes: Vec<u8> = Vec::new();
    let mut size = HEADER_PREFIX;
    loop {
        let response = client
            .get(&url)
            .header(header::RANGE, format!("bytes={}-{}", bytes.len(), size - 1))
            .send()
            .await
            .context("Couldn't reach Hugging Face")?;
        let response = answered(response)?;
        // Anything but the part asked for would be the whole file.
        if response.status() != StatusCode::PARTIAL_CONTENT {
            bail!("Hugging Face didn't send {}'s header on its own", filename);
        }
        let total = response
            .headers()
            .get(header::CONTENT_RANGE)
            .and_then(|range| range.to_str().ok())
            .and_then(|range| range.rsplit('/').next()?.parse::<u64>().ok())
            .unwrap_or(0);
        bytes.extend_from_slice(&response.bytes().await?);
        match probe_header(&bytes) {
            Ok(probe) => return Ok((probe, total)),
            Err(GgufError::Truncated { needed }) if bytes.len() == size => {
                let next = needed.max(size * 2).min(MAX_HEADER_PREFIX);
                if next <= size {
                    bail!("{}'s header is too large to read", filename);
                }
                size = next;
            }
            Err(e) => bail!("{}: {}", filename, e),
        }
    }
}

fn client() -> Result<Client> {
    Ok(Client::builder()
        .connect_timeout(CONNECT_TIMEOUT)
        .timeout(TIMEOUT)
        .user_agent(concat!("WinParakeet/", env!("CARGO_PKG_VERSION")))
        .build()?)
}

/// The response, or why the Hub refused.
fn answered(response: Response) -> Result<Response> {
    match response.status() {
        status if status.is_success() => Ok(response),
        StatusCode::TOO_MANY_REQUESTS => Err(anyhow!(
            "Hugging Face is limiting requests. Try again in a few minutes."
        )),
        // The Hub answers 401 for a repository that doesn't exist, too.
        StatusCode::UNAUTHORIZED | StatusCode::FORBIDDEN | StatusCode::NOT_FOUND => Err(anyhow!(
            "Hugging Face has no public repository or file by that name."
        )),
        status => Err(anyhow!("Hugging Face answered {}", status)),
    }
}

/// `org/name`, each part safe to put in a URL path.
fn check_repo_id(repo_id: &str) -> Result<()> {
    match repo_id.split_once('/') {
        Some((org, name)) if is_name(org) && is_name(name) => Ok(()),
        _ => Err(anyhow!("{} isn't a Hugging Face repository", repo_id)),
    }
}

/// A repository, revision or top-level file name: nothing that would change
/// the URL it is put in.
fn is_name(name: &str) -> bool {
    !name.is_empty()
        && !name.starts_with('.')
        && name
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-' | '+'))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn listed(id: &str, downloads: u64, speech: bool, library: &str, arch: Option<&str>) -> Listed {
        Listed {
            id: id.into(),
            downloads,
            pipeline_tag: speech.then(|| SPEECH_RECOGNITION.to_string()),
            library_name: (!library.is_empty()).then(|| library.to_string()),
            gguf: arch.map(|arch| ListedGguf {
                architecture: (!arch.is_empty()).then(|| arch.to_string()),
            }),
        }
    }

    #[test]
    fn results_say_what_runs_and_put_it_first() {
        let ggufs = vec![
            listed(
                "mudler/parakeet-cpp-gguf",
                900,
                true,
                "parakeet.cpp",
                Some("parakeet"),
            ),
            listed(
                "someone/parakeet-gguf",
                5,
                false,
                ENGINE_LIBRARY,
                Some("parakeet"),
            ),
            // An LLM that happens to match the words.
            listed("llm/parakeet-chat-GGUF", 9_000, false, "", Some("llama")),
            listed("ggml-org/Qwen3-ASR-GGUF", 700, true, "", Some("qwen3vl")),
        ];
        let speech = vec![
            listed("nvidia/parakeet-tdt", 5_000, true, "nemo", None),
            listed(
                "mudler/parakeet-cpp-gguf",
                900,
                true,
                "parakeet.cpp",
                Some("parakeet"),
            ),
            listed("odd/no-arch-gguf", 1, true, "", Some("")),
        ];
        let found: Vec<(String, HubFit)> = results(ggufs, speech)
            .into_iter()
            .map(|m| (m.repo_id, m.fit))
            .collect();
        assert_eq!(
            found,
            [
                ("someone/parakeet-gguf".to_string(), HubFit::Runs),
                ("mudler/parakeet-cpp-gguf".to_string(), HubFit::Untested),
                (
                    "ggml-org/Qwen3-ASR-GGUF".to_string(),
                    HubFit::OtherArchitecture
                ),
                ("odd/no-arch-gguf".to_string(), HubFit::OtherArchitecture),
                ("nvidia/parakeet-tdt".to_string(), HubFit::NotGguf),
            ]
        );
    }

    #[test]
    fn a_hub_url_is_searched_by_its_repository() {
        assert_eq!(search_terms("  whisper large "), "whisper large");
        assert_eq!(search_terms("org/name"), "org/name");
        assert_eq!(search_terms("https://huggingface.co/org/name"), "org/name");
        assert_eq!(
            search_terms("https://huggingface.co/org/name/tree/main"),
            "org/name"
        );
        assert_eq!(search_terms("https://hf.co/org/name/"), "org/name");
        assert_eq!(
            search_terms("https://example.com/org/name"),
            "https://example.com/org/name"
        );
    }

    #[test]
    fn only_plain_names_reach_a_url() {
        assert!(check_repo_id("handy-computer/Qwen3-ASR-0.6B-gguf").is_ok());
        for bad in [
            "name",
            "org/",
            "/name",
            "org/na me",
            "org/name/extra",
            "org/../x",
            "org/a?b",
        ] {
            assert!(check_repo_id(bad).is_err(), "{bad}");
        }
        assert!(is_name("Qwen3-ASR-0.6B-Q8_0.gguf"));
        assert!(!is_name("a/b.gguf"));
        assert!(!is_name("a%2Fb.gguf"));
    }
}
