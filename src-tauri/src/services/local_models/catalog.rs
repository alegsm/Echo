use serde::{Deserialize, Serialize};

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) enum ModelId {
    #[serde(rename = "parakeet-v3-q4-k-m")]
    Q4,
    #[serde(rename = "parakeet-v3-q8-0")]
    Q8,
}

#[derive(Clone, Copy, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct Model {
    pub model_id: ModelId,
    pub source: &'static str,
    pub revision: &'static str,
    pub filename: &'static str,
    pub bytes: u64,
    pub sha256: &'static str,
    pub languages: &'static [&'static str],
    pub notice: &'static str,
    pub license: &'static str,
}

impl Model {
    pub fn url(self) -> String {
        format!(
            "{}/resolve/{}/{}",
            self.source, self.revision, self.filename
        )
    }
}

pub(super) const Q4: Model = Model {
    model_id: ModelId::Q4,
    source: "https://huggingface.co/handy-computer/parakeet-tdt-0.6b-v3-gguf",
    revision: "d8d8c32cb2017c57e5307767343e97870f8a7f53",
    filename: "parakeet-tdt-0.6b-v3-Q4_K_M.gguf",
    bytes: 485_425_504,
    sha256: "b68557be1e3c40207fd7c4bd9d63f1d3316b963f15325bfb0cc16a8bb0ffd181",
    languages: &[
        "Bulgarian",
        "Croatian",
        "Czech",
        "Danish",
        "Dutch",
        "English",
        "Estonian",
        "Finnish",
        "French",
        "German",
        "Greek",
        "Hungarian",
        "Italian",
        "Latvian",
        "Lithuanian",
        "Maltese",
        "Polish",
        "Portuguese",
        "Romanian",
        "Russian",
        "Slovak",
        "Slovenian",
        "Spanish",
        "Swedish",
        "Ukrainian",
    ],
    notice: include_str!("NOTICE"),
    license: include_str!("CC-BY-4.0.txt"),
};

pub(super) const Q8: Model = Model {
    model_id: ModelId::Q8,
    filename: "parakeet-tdt-0.6b-v3-Q8_0.gguf",
    bytes: 739_508_576,
    sha256: "5859f77944efcd8eafa23a6350731960b2b55b2203df51f319665c807d802cc7",
    ..Q4
};
