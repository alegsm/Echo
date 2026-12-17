use serde::Serialize;

#[derive(Clone, Copy, Debug, Serialize)]
pub(crate) struct Model {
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

pub(super) const MODEL: Model = Model {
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
