use serde::{Deserialize, Serialize};

// ---------------------------------------------------------------------------
// Local ASR — request / response DTOs
// ---------------------------------------------------------------------------

/// Model tier — mirrors `aionui_local_asr::catalog::ModelTier` on the wire.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum LocalAsrModelTier {
    Default,
    Fast,
    HighAccuracy,
    Dialect,
    Multilingual,
}

/// A catalog entry for one model.
#[derive(Debug, Clone, Serialize)]
pub struct LocalAsrModel {
    /// Stable id, e.g. `paraformer-zh-small-2024-03-09`.
    pub model_id: String,
    pub display_name: String,
    pub description: String,
    pub tier: LocalAsrModelTier,
    /// Download size of the packaged archive, in bytes.
    pub size_bytes: u64,
    /// Whether the model is installed and ready to use.
    pub installed: bool,
    /// Ids of models this one depends on (e.g. the punctuation model).
    pub requires: Vec<String>,
}

/// A catalog entry for one runtime (the inference engine binary package).
#[derive(Debug, Clone, Serialize)]
pub struct LocalAsrRuntime {
    pub runtime_id: String,
    pub version: String,
    /// Whether the runtime is installed and ready to use.
    pub installed: bool,
    /// Platform the entry targets, e.g. `osx-x64`.
    pub platform: String,
    /// Download size of the packaged archive, in bytes.
    pub size_bytes: u64,
}

/// Response of `GET /api/local-asr/catalog`.
#[derive(Debug, Clone, Serialize)]
pub struct LocalAsrCatalogResponse {
    pub runtimes: Vec<LocalAsrRuntime>,
    pub models: Vec<LocalAsrModel>,
}

/// Progress of one download/install task.
#[derive(Debug, Clone, Serialize)]
pub struct LocalAsrDownloadProgress {
    /// Task id returned by the install call.
    pub task_id: String,
    /// The catalog id the task is working on.
    pub file_name: String,
    pub downloaded_bytes: u64,
    pub total_bytes: u64,
    /// `pending` | `downloading` | `done` | `failed`.
    pub status: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
}

/// Response of `POST /api/local-asr/models/{id}/install`.
#[derive(Debug, Clone, Serialize)]
pub struct LocalAsrInstallResponse {
    pub task_id: String,
}

/// Response of `POST /api/local-asr/runtimes/{id}/install`.
#[derive(Debug, Clone, Serialize)]
pub struct LocalAsrRuntimeInstallResponse {
    pub task_id: String,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tiers_use_kebab_case_on_the_wire() {
        assert_eq!(
            serde_json::to_value(LocalAsrModelTier::HighAccuracy).unwrap(),
            "high-accuracy"
        );
        assert_eq!(serde_json::to_value(LocalAsrModelTier::Default).unwrap(), "default");
    }

    #[test]
    fn optional_error_is_omitted_when_absent() {
        let p = LocalAsrDownloadProgress {
            task_id: "t".into(),
            file_name: "f".into(),
            downloaded_bytes: 1,
            total_bytes: 2,
            status: "downloading".into(),
            error: None,
        };
        let json = serde_json::to_value(&p).unwrap();
        assert!(json.get("error").is_none());
        assert_eq!(json["status"], "downloading");
    }

    #[test]
    fn the_catalog_carries_models_and_runtimes() {
        let response = LocalAsrCatalogResponse {
            runtimes: vec![LocalAsrRuntime {
                runtime_id: "sherpa-onnx".into(),
                version: "v2.0.4".into(),
                installed: true,
                platform: "osx-x64".into(),
                size_bytes: 33_829_674,
            }],
            models: vec![LocalAsrModel {
                model_id: "m".into(),
                display_name: "M".into(),
                description: String::new(),
                tier: LocalAsrModelTier::Default,
                size_bytes: 77_920_048,
                installed: false,
                requires: vec!["p".into()],
            }],
        };
        let json = serde_json::to_value(&response).unwrap();
        assert_eq!(json["runtimes"][0]["installed"], true);
        assert_eq!(json["models"][0]["tier"], "default");
        assert_eq!(json["models"][0]["requires"][0], "p");
    }
}
