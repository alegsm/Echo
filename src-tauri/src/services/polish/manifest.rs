//! ONIVO revision 80c6420de10bcccdd8fb3fbe4ca1ec88a0f570f6 and the b13171 macOS arm64 runtime.
//! A zero-length record pins a relative alias, never a file to follow.
pub(super) type Entry = (&'static str, u64, &'static str);
pub(super) const MODEL: Entry = (
    "ONIVO-Qwen3.5-0.8B-LoRA-Q4_K_M.gguf",
    529289408,
    "f3d9a9e7474bdda2d96a5216f8721fc552d51e79c8a3fd3ad7488768d17e0aec",
);
pub(super) const RUNTIME: &[Entry] = &[
    (
        "libggml-metal.1.2.0.dylib",
        6795704,
        "cf2b6f2b60b698bd5a9d7e709857b24d4606525a0c26410058383b1e9c58fb15",
    ),
    ("libggml.1.dylib", 0, "libggml.1.2.0.dylib"),
    ("libggml-metal.1.dylib", 0, "libggml-metal.1.2.0.dylib"),
    ("libggml.dylib", 0, "libggml.1.dylib"),
    ("libmtmd.dylib", 0, "libmtmd.1.dylib"),
    (
        "libllama-server-impl.dylib",
        9808632,
        "2c4c38a06c2ac133876d0df3730b012f12cc93b02b72dc57118e04be4bacddf8",
    ),
    ("libggml-base.dylib", 0, "libggml-base.1.dylib"),
    ("libggml-rpc.1.dylib", 0, "libggml-rpc.1.2.0.dylib"),
    (
        "libggml-blas.1.2.0.dylib",
        58776,
        "4b9151acb5060111cb53a78b0e05ae12f713fb2aeb8f7932072ba4818d1e26bc",
    ),
    (
        "libggml-base.1.2.0.dylib",
        790872,
        "0f51759555ae79a31a2af5ded1a40742a73ed8eed6c00328220e4cc66056785a",
    ),
    ("libllama.1.dylib", 0, "libllama.1.1.1.dylib"),
    ("libggml-blas.dylib", 0, "libggml-blas.1.dylib"),
    ("libmtmd.1.dylib", 0, "libmtmd.1.1.1.dylib"),
    (
        "libllama-completion-impl.dylib",
        123584,
        "373fdd672eeb4269b8e6b6685a29394d909f46a2271b84e7b9ee33c3ea0b68e5",
    ),
    (
        "libllama-bench-impl.dylib",
        323304,
        "3ded84aa60ebf221abc411dcda144de0032269f71e01d910b5c5986df3ae0c8a",
    ),
    ("libllama.dylib", 0, "libllama.1.dylib"),
    (
        "libllama-perplexity-impl.dylib",
        156320,
        "38408c6c12a7c459bf03302d51fa84a84f79f6a97408a3d37152af6eeeef4ee1",
    ),
    ("libggml-cpu.dylib", 0, "libggml-cpu.1.dylib"),
    ("libggml-metal.dylib", 0, "libggml-metal.1.dylib"),
    (
        "libllama-quantize-impl.dylib",
        114912,
        "8cf475bf390d6ea22ee2ba9468416a0986cd54e7e18277b221c3a388b3721de0",
    ),
    (
        "libllama.1.1.1.dylib",
        4309152,
        "8852c9b6e5a2a795f9e645420a835800c7846652decaad08988f53624ce4a17f",
    ),
    (
        "libmtmd.1.1.1.dylib",
        2263344,
        "99df10f0fffa87847733b8e594421ee77a53ffabb6590ea57e3f3e20918c9152",
    ),
    (
        "libllama-common.1.1.1.dylib",
        8523608,
        "96f5d194a1c79d71dff3a35eed21ebb6facdd3e8ed43fbaf868de9b62fad7ebe",
    ),
    ("libggml-cpu.1.dylib", 0, "libggml-cpu.1.2.0.dylib"),
    ("libggml-base.1.dylib", 0, "libggml-base.1.2.0.dylib"),
    (
        "libllama-cli-impl.dylib",
        255224,
        "1aa2e0451e003960645d357c5a9b5e3532b68dcf4691ad08994caf8a2a6610fe",
    ),
    ("libggml-blas.1.dylib", 0, "libggml-blas.1.2.0.dylib"),
    (
        "libggml.1.2.0.dylib",
        60016,
        "584c41dd68ce78b360f4e979217b1510b4b95624de2374fbec8e8db97d46980d",
    ),
    (
        "llama-server",
        49984,
        "4f93ed7028b726f0df2db407d81621d939c7afff92625abd48ae1bba8f74bed6",
    ),
    (
        "libllama-batched-bench-impl.dylib",
        56512,
        "e09f891f322b2f5ba7844003b92a8f327e47e519455e78ad75181773971b8e23",
    ),
    ("libllama-common.dylib", 0, "libllama-common.1.dylib"),
    ("libllama-common.1.dylib", 0, "libllama-common.1.1.1.dylib"),
    (
        "libggml-cpu.1.2.0.dylib",
        993952,
        "f31da83539d94c34957eec3604c27d8fd35995535ac04bf629bd6b16b7bd78a9",
    ),
    (
        "libllama-fit-params-impl.dylib",
        56352,
        "02cad045c6cbb091a1604dafc8b015fb1b56da99aea83ba2d144be4d52d689c3",
    ),
    (
        "libggml-rpc.1.2.0.dylib",
        266560,
        "21fd7cccd50ea60487fabb89ebe2da98bdbcec1b61a2272d0c71879c03e65415",
    ),
    ("libggml-rpc.dylib", 0, "libggml-rpc.1.dylib"),
];

#[derive(Clone, Copy, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "lowercase")]
pub(crate) enum ModelId {
    Onivo,
    S1,
}

pub(super) const S1: Entry = (
    "s1-mini-q4_k_m.gguf",
    484219808,
    "3b41ebe2502cbd03e811d5d16b022f5ab551eda58d62597d152f89535003c634",
);

#[cfg(all(target_os = "macos", target_arch = "aarch64"))]
pub(super) const ARCHIVE: Entry = (
    "llama-b13171-bin-macos-arm64.tar.gz",
    17281988,
    "2aabc6be47f7287c30c734c6af2118a765b8e1db17bde84af3a34c134561d84b",
);

#[cfg(all(target_os = "macos", target_arch = "aarch64"))]
impl ModelId {
    pub fn model(self) -> Entry {
        match self {
            Self::Onivo => MODEL,
            Self::S1 => S1,
        }
    }
    pub fn install(self) -> &'static str {
        match self {
            Self::Onivo => "installed",
            Self::S1 => "installed-s1",
        }
    }
    pub fn prepared(self) -> &'static str {
        match self {
            Self::Onivo => "prepared-onivo",
            Self::S1 => "prepared-s1",
        }
    }
    pub fn partial(self) -> &'static str {
        match self {
            Self::Onivo => "partial-onivo",
            Self::S1 => "partial-s1",
        }
    }
    pub fn url(self) -> String {
        let source = match self {
            Self::Onivo => "minomonchan/ONIVO-speech-correction-v2-GGUF/resolve/80c6420de10bcccdd8fb3fbe4ca1ec88a0f570f6",
            Self::S1 => "superwhisper/s1-mini-GGUF/resolve/34add00a48a2e5d24e5a4ee5405a99620a3a240c",
        };
        format!("https://huggingface.co/{source}/{}", self.model().0)
    }
}
