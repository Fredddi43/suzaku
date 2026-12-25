//! CPU builds of Microsoft ONNX Runtime. The archive checksum is from the upstream
//! v1.23.2 release. Pin the extracted library separately so a forged download marker
//! or a damaged install cannot make the dynamic loader accept a different binary.

use super::Artifact;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct Runtime {
    pub archive: Artifact,
    pub library: Artifact,
}

pub(super) fn current() -> Option<Runtime> {
    for_platform(std::env::consts::OS, std::env::consts::ARCH)
}

fn for_platform(os: &str, arch: &str) -> Option<Runtime> {
    Some(match (os, arch) {
        ("linux", "aarch64") => Runtime {
            archive: Artifact {
                name: "onnxruntime-linux-aarch64-1.23.2.tgz",
                bytes: 7_254_068,
                sha: "7c63c73560ed76b1fac6cff8204ffe34fe180e70d6582b5332ec094810241e5c",
            },
            library: Artifact {
                name: "libonnxruntime.so.1.23.2",
                bytes: 18_693_384,
                sha: "648ffa64fbe027ae27139109410900cf776a030dec2dbbac51053318cc44c286",
            },
        },
        ("linux", "x86_64") => Runtime {
            archive: Artifact {
                name: "onnxruntime-linux-x64-1.23.2.tgz",
                bytes: 8_309_231,
                sha: "1fa4dcaef22f6f7d5cd81b28c2800414350c10116f5fdd46a2160082551c5f9b",
            },
            library: Artifact {
                name: "libonnxruntime.so.1.23.2",
                bytes: 22_326_072,
                sha: "13ab8084954fa4a47c777880180b90810d6020f021441395712b48a75b74c68b",
            },
        },
        ("macos", "aarch64") => Runtime {
            archive: Artifact {
                name: "onnxruntime-osx-arm64-1.23.2.tgz",
                bytes: 9_999_931,
                sha: "b4d513ab2b26f088c66891dbbc1408166708773d7cc4163de7bdca0e9bbb7856",
            },
            library: Artifact {
                name: "libonnxruntime.1.23.2.dylib",
                bytes: 35_138_784,
                sha: "d306d2bc768540766c7ed8a1e0ff05d2870c77a934ebeee4a7bafa1b732ef299",
            },
        },
        ("macos", "x86_64") => Runtime {
            archive: Artifact {
                name: "onnxruntime-osx-x86_64-1.23.2.tgz",
                bytes: 11_676_322,
                sha: "d10359e16347b57d9959f7e80a225a5b4a66ed7d7e007274a15cae86836485a6",
            },
            library: Artifact {
                name: "libonnxruntime.1.23.2.dylib",
                bytes: 39_742_608,
                sha: "8c9c78de65ea3786f987c0d980e9c1b13a3a5fbc6b3e2965ba05b450e6e4c054",
            },
        },
        ("windows", "x86_64") => Runtime {
            archive: Artifact {
                name: "onnxruntime-win-x64-1.23.2.zip",
                bytes: 78_127_794,
                sha: "0b38df9af21834e41e73d602d90db5cb06dbd1ca618948b8f1d66d607ac9f3cd",
            },
            library: Artifact {
                name: "onnxruntime.dll",
                bytes: 14_186_016,
                sha: "dec964ab1ee36cc9b0ae247d13b376627992fc57dec0454354017ab8fd84f1ea",
            },
        },
        ("windows", "aarch64") => Runtime {
            archive: Artifact {
                name: "onnxruntime-win-arm64-1.23.2.zip",
                bytes: 78_932_411,
                sha: "1cfe88b6435df3b5fb0e9f6bd7d6f5df1e887b6174de7f6e2a47bab956f3f168",
            },
            library: Artifact {
                name: "onnxruntime.dll",
                bytes: 14_868_512,
                sha: "99a11bb077f723a81d100fd98099f332e4178bbb7025ac10fd40699a0b82c2f0",
            },
        },
        _ => return None,
    })
}
