//! Builds the compact ACVP SLH-DSA vector file used by the `crypto` tests.
//!
//! The NIST ACVP `internalProjection.json` files are tens of megabytes and
//! consist mostly of hex-encoded signatures. This tool selects a stratified
//! subset covering every parameter set, every operation and every verification
//! failure reason, then writes it as a small CBOR file with byte-string fields.

use std::{
    collections::{BTreeMap, BTreeSet},
    env, fs,
    path::{Path, PathBuf},
    process::{self, Command},
};

use getopts::Options;

const DEFAULT_COMMIT: &str = "975de31eb83d87039ec88934fdc47d8c312b892d";
const FORMAT_VERSION: u8 = 1;

const PARAMETER_SETS: [&str; 12] = [
    "SLH-DSA-SHA2-128s",
    "SLH-DSA-SHA2-128f",
    "SLH-DSA-SHA2-192s",
    "SLH-DSA-SHA2-192f",
    "SLH-DSA-SHA2-256s",
    "SLH-DSA-SHA2-256f",
    "SLH-DSA-SHAKE-128s",
    "SLH-DSA-SHAKE-128f",
    "SLH-DSA-SHAKE-192s",
    "SLH-DSA-SHAKE-192f",
    "SLH-DSA-SHAKE-256s",
    "SLH-DSA-SHAKE-256f",
];

const REPRESENTATIVE_SETS: [&str; 4] = [
    "SLH-DSA-SHA2-128f",
    "SLH-DSA-SHAKE-128f",
    "SLH-DSA-SHA2-192s",
    "SLH-DSA-SHAKE-256f",
];

const REASONS: [&str; 6] = ["R", "SIGFORS", "SIGHT", "message", "too_small", "too_large"];

#[derive(json::Decode)]
#[json(rename_all = "camelCase")]
struct KeyGenFile {
    test_groups: Vec<KeyGenGroup>,
}

#[derive(json::Decode)]
#[json(rename_all = "camelCase")]
struct KeyGenGroup {
    parameter_set: String,
    tests: Vec<KeyGenTest>,
}

#[derive(json::Decode)]
#[json(rename_all = "camelCase")]
struct KeyGenTest {
    tc_id: u64,
    sk_seed: String,
    sk_prf: String,
    pk_seed: String,
    sk: String,
    pk: String,
}

#[derive(json::Decode)]
#[json(rename_all = "camelCase")]
struct SigGenFile {
    test_groups: Vec<SigGenGroup>,
}

#[derive(json::Decode)]
#[json(rename_all = "camelCase")]
struct SigGenGroup {
    parameter_set: String,
    deterministic: bool,
    signature_interface: String,
    pre_hash: String,
    tests: Vec<SigGenTest>,
}

#[derive(json::Decode)]
#[json(rename_all = "camelCase")]
struct SigGenTest {
    tc_id: u64,
    sk: String,
    pk: String,
    message: String,
    signature: String,
    #[json(default)]
    context: Option<String>,
    #[json(default)]
    additional_randomness: Option<String>,
}

#[derive(json::Decode)]
#[json(rename_all = "camelCase")]
struct SigVerFile {
    test_groups: Vec<SigVerGroup>,
}

#[derive(json::Decode)]
#[json(rename_all = "camelCase")]
struct SigVerGroup {
    parameter_set: String,
    signature_interface: String,
    pre_hash: String,
    tests: Vec<SigVerTest>,
}

#[derive(json::Decode)]
#[json(rename_all = "camelCase")]
struct SigVerTest {
    tc_id: u64,
    pk: String,
    message: String,
    signature: String,
    test_passed: bool,
    #[json(default)]
    context: Option<String>,
    #[json(default)]
    reason: Option<String>,
}

#[derive(Clone, cbor::Encode)]
struct VectorFile {
    format: u8,
    source: String,
    commit: String,
    keygen: Vec<KeyGenRecord>,
    siggen: Vec<SigGenRecord>,
    sigver: Vec<SigVerRecord>,
}

#[derive(Clone, cbor::Encode)]
#[cbor(array)]
struct KeyGenRecord {
    tc_id: u64,
    parameter_set: String,
    #[cbor(bytes)]
    sk_seed: Vec<u8>,
    #[cbor(bytes)]
    sk_prf: Vec<u8>,
    #[cbor(bytes)]
    pk_seed: Vec<u8>,
    #[cbor(bytes)]
    sk: Vec<u8>,
    #[cbor(bytes)]
    pk: Vec<u8>,
}

#[derive(Clone, cbor::Encode)]
#[cbor(array)]
struct SigGenRecord {
    tc_id: u64,
    parameter_set: String,
    deterministic: bool,
    interface: u8,
    #[cbor(bytes)]
    message: Vec<u8>,
    #[cbor(bytes)]
    context: Vec<u8>,
    #[cbor(bytes)]
    opt_rand: Vec<u8>,
    #[cbor(bytes)]
    sk: Vec<u8>,
    #[cbor(bytes)]
    pk: Vec<u8>,
    #[cbor(bytes)]
    signature: Vec<u8>,
}

#[derive(Clone, cbor::Encode)]
#[cbor(array)]
struct SigVerRecord {
    tc_id: u64,
    parameter_set: String,
    interface: u8,
    #[cbor(bytes)]
    message: Vec<u8>,
    #[cbor(bytes)]
    context: Vec<u8>,
    #[cbor(bytes)]
    pk: Vec<u8>,
    #[cbor(bytes)]
    signature: Vec<u8>,
    expected: bool,
    reason: String,
}

fn decode_hex(field: &str, value: &str) -> Result<Vec<u8>, String> {
    return hex::decode(value).map_err(|err| format!("invalid hex in {field}: {err}"));
}

fn reason_code(reason: &str) -> &'static str {
    if reason.contains("modified signature - R") {
        return "R";
    }
    if reason.contains("modified signature - SIGFORS") {
        return "SIGFORS";
    }
    if reason.contains("modified signature - SIGHT") {
        return "SIGHT";
    }
    if reason.contains("modified message") {
        return "message";
    }
    if reason.contains("too small") {
        return "too_small";
    }
    if reason.contains("too large") {
        return "too_large";
    }
    return "invalid";
}

fn select_keygen(file: &KeyGenFile) -> Result<Vec<KeyGenRecord>, String> {
    let mut out = Vec::new();
    for group in &file.test_groups {
        for test in &group.tests {
            out.push(KeyGenRecord {
                tc_id: test.tc_id,
                parameter_set: group.parameter_set.clone(),
                sk_seed: decode_hex("skSeed", &test.sk_seed)?,
                sk_prf: decode_hex("skPrf", &test.sk_prf)?,
                pk_seed: decode_hex("pkSeed", &test.pk_seed)?,
                sk: decode_hex("sk", &test.sk)?,
                pk: decode_hex("pk", &test.pk)?,
            });
        }
    }
    return Ok(out);
}

fn push_siggen(
    out: &mut Vec<SigGenRecord>,
    group: &SigGenGroup,
    test: &SigGenTest,
    interface: u8,
) -> Result<(), String> {
    let opt_rand = if group.deterministic {
        Vec::new()
    } else {
        let randomness = test
            .additional_randomness
            .as_deref()
            .ok_or_else(|| format!("hedged sigGen tcId {} has no additionalRandomness", test.tc_id))?;
        decode_hex("additionalRandomness", randomness)?
    };
    out.push(SigGenRecord {
        tc_id: test.tc_id,
        parameter_set: group.parameter_set.clone(),
        deterministic: group.deterministic,
        interface,
        message: decode_hex("message", &test.message)?,
        context: match test.context.as_deref() {
            Some(context) if interface == 0 => decode_hex("context", context)?,
            _ => Vec::new(),
        },
        opt_rand,
        sk: decode_hex("sk", &test.sk)?,
        pk: decode_hex("pk", &test.pk)?,
        signature: decode_hex("signature", &test.signature)?,
    });
    return Ok(());
}

fn select_siggen(file: &SigGenFile) -> Result<Vec<SigGenRecord>, String> {
    let mut out = Vec::new();
    let mut deterministic_external = BTreeSet::new();
    let mut hedged_external = BTreeSet::new();
    let mut deterministic_internal = BTreeSet::new();

    for group in &file.test_groups {
        let external = group.signature_interface == "external" && group.pre_hash == "pure";
        let internal = group.signature_interface == "internal" && group.pre_hash == "none";
        if !external && !internal {
            continue;
        }

        for test in &group.tests {
            if external {
                let selected = if group.deterministic {
                    deterministic_external.insert(group.parameter_set.clone())
                } else {
                    hedged_external.insert(group.parameter_set.clone())
                };
                if selected {
                    push_siggen(&mut out, group, test, 0)?;
                }
            } else if internal && group.deterministic && deterministic_internal.insert(group.parameter_set.clone()) {
                push_siggen(&mut out, group, test, 1)?;
            }
        }
    }
    return Ok(out);
}

fn select_sigver(file: &SigVerFile) -> Result<Vec<SigVerRecord>, String> {
    let mut out = Vec::new();
    let mut valid = BTreeSet::new();
    let mut reasons: BTreeMap<String, BTreeSet<&'static str>> = BTreeMap::new();

    for group in &file.test_groups {
        if group.signature_interface != "external" || group.pre_hash != "pure" {
            continue;
        }
        let representative = REPRESENTATIVE_SETS.contains(&group.parameter_set.as_str());
        for test in &group.tests {
            let reason = reason_code(test.reason.as_deref().unwrap_or(""));
            let take = if test.test_passed {
                valid.insert(group.parameter_set.clone())
            } else if representative && reason != "invalid" {
                reasons.entry(group.parameter_set.clone()).or_default().insert(reason)
            } else {
                false
            };
            if !take {
                continue;
            }

            out.push(SigVerRecord {
                tc_id: test.tc_id,
                parameter_set: group.parameter_set.clone(),
                interface: 0,
                message: decode_hex("message", &test.message)?,
                context: match test.context.as_deref() {
                    Some(context) => decode_hex("context", context)?,
                    None => Vec::new(),
                },
                pk: decode_hex("pk", &test.pk)?,
                signature: decode_hex("signature", &test.signature)?,
                expected: test.test_passed,
                reason: if test.test_passed {
                    String::new()
                } else {
                    reason.to_string()
                },
            });
        }
    }
    return Ok(out);
}

fn check_coverage(keygen: &[KeyGenRecord], siggen: &[SigGenRecord], sigver: &[SigVerRecord]) -> Result<(), String> {
    let keygen_sets: BTreeSet<&str> = keygen.iter().map(|r| r.parameter_set.as_str()).collect();
    let mut missing = Vec::new();
    for set in PARAMETER_SETS {
        if !keygen_sets.contains(set) {
            missing.push(format!("keyGen {set}"));
        }
        if !siggen
            .iter()
            .any(|r| r.parameter_set == set && r.interface == 0 && r.deterministic)
        {
            missing.push(format!("deterministic external sigGen {set}"));
        }
        if !siggen
            .iter()
            .any(|r| r.parameter_set == set && r.interface == 0 && !r.deterministic)
        {
            missing.push(format!("hedged external sigGen {set}"));
        }
        if !siggen
            .iter()
            .any(|r| r.parameter_set == set && r.interface == 1 && r.deterministic)
        {
            missing.push(format!("deterministic internal sigGen {set}"));
        }
        if !sigver.iter().any(|r| r.parameter_set == set && r.expected) {
            missing.push(format!("valid sigVer {set}"));
        }
    }

    for set in REPRESENTATIVE_SETS {
        let seen: BTreeSet<&str> = sigver
            .iter()
            .filter(|r| r.parameter_set == set)
            .map(|r| r.reason.as_str())
            .collect();
        for reason in REASONS {
            if !seen.contains(reason) {
                missing.push(format!("sigVer {set} reason {reason}"));
            }
        }
    }

    if missing.is_empty() {
        return Ok(());
    }
    return Err(format!("vector coverage is incomplete:\n  {}", missing.join("\n  ")));
}

fn fetch(commit: &str, dir: &Path) -> Result<(PathBuf, PathBuf, PathBuf), String> {
    fs::create_dir_all(dir).map_err(|err| format!("cannot create {}: {err}", dir.display()))?;
    let base = format!("https://raw.githubusercontent.com/usnistgov/ACVP-Server/{commit}/gen-val/json-files");
    let mut paths = Vec::new();
    for name in ["keyGen", "sigGen", "sigVer"] {
        let url = format!("{base}/SLH-DSA-{name}-FIPS205/internalProjection.json");
        let path = dir.join(format!("SLH-DSA-{name}-FIPS205.json"));
        let status = Command::new("curl")
            .args(["-fsSL", "-o"])
            .arg(&path)
            .arg(&url)
            .status()
            .map_err(|err| format!("cannot run curl (needed for --fetch): {err}"))?;
        if !status.success() {
            return Err(format!("curl failed for {url}"));
        }
        paths.push(path);
    }
    return Ok((paths.remove(0), paths.remove(0), paths.remove(0)));
}

fn usage(program: &str, opts: &Options) -> String {
    return opts.usage(&format!(
        "Usage: {program} [--fetch] [--commit <sha>] [--keygen <json>] [--siggen <json>] [--sigver <json>] --output <cbor>"
    ));
}

fn run() -> Result<(), String> {
    let program = env::args().next().unwrap_or_else(|| "slh_dsa_vectors".into());
    let mut opts = Options::new();
    opts.optflag("h", "help", "print this help");
    opts.optflag("", "fetch", "download the pinned ACVP files with curl");
    opts.optopt("", "commit", "ACVP-Server commit to fetch", "SHA");
    opts.optopt("", "keygen", "path to SLH-DSA-keyGen-FIPS205/internalProjection.json", "PATH");
    opts.optopt("", "siggen", "path to SLH-DSA-sigGen-FIPS205/internalProjection.json", "PATH");
    opts.optopt("", "sigver", "path to SLH-DSA-sigVer-FIPS205/internalProjection.json", "PATH");
    opts.optopt("", "output", "output CBOR file", "PATH");

    let matches = opts
        .parse(env::args().skip(1).collect::<Vec<_>>())
        .map_err(|err| format!("{err}\n{}", usage(&program, &opts)))?;
    if matches.opt_present("help") {
        println!("{}", usage(&program, &opts));
        return Ok(());
    }

    let output = matches.opt_str("output").ok_or_else(|| usage(&program, &opts))?;
    let commit = matches.opt_str("commit").unwrap_or_else(|| DEFAULT_COMMIT.into());

    let (keygen_path, siggen_path, sigver_path) = if matches.opt_present("fetch") {
        fetch(&commit, &env::temp_dir().join("slh_dsa_vectors"))?
    } else {
        let keygen = matches.opt_str("keygen").ok_or_else(|| usage(&program, &opts))?;
        let siggen = matches.opt_str("siggen").ok_or_else(|| usage(&program, &opts))?;
        let sigver = matches.opt_str("sigver").ok_or_else(|| usage(&program, &opts))?;
        (PathBuf::from(keygen), PathBuf::from(siggen), PathBuf::from(sigver))
    };

    let read = |path: &Path| fs::read_to_string(path).map_err(|err| format!("cannot read {}: {err}", path.display()));
    let keygen_file: KeyGenFile = json::from_str(&read(&keygen_path)?).map_err(|err| format!("keyGen JSON: {err}"))?;
    let siggen_file: SigGenFile = json::from_str(&read(&siggen_path)?).map_err(|err| format!("sigGen JSON: {err}"))?;
    let sigver_file: SigVerFile = json::from_str(&read(&sigver_path)?).map_err(|err| format!("sigVer JSON: {err}"))?;

    let keygen = select_keygen(&keygen_file)?;
    let siggen = select_siggen(&siggen_file)?;
    let sigver = select_sigver(&sigver_file)?;
    check_coverage(&keygen, &siggen, &sigver)?;

    let file = VectorFile {
        format: FORMAT_VERSION,
        source: "NIST ACVP-Server gen-val/json-files/SLH-DSA-{keyGen,sigGen,sigVer}-FIPS205".into(),
        commit: commit.clone(),
        keygen: keygen.clone(),
        siggen: siggen.clone(),
        sigver: sigver.clone(),
    };
    let bytes = cbor::to_canonical_vec(&file);
    fs::write(&output, &bytes).map_err(|err| format!("cannot write {output}: {err}"))?;

    println!("wrote {output}: {} bytes", bytes.len());
    println!("keyGen {}, sigGen {}, sigVer {}", keygen.len(), siggen.len(), sigver.len());
    println!("ACVP-Server commit {commit}");
    return Ok(());
}

fn main() {
    if let Err(err) = run() {
        eprintln!("error: {err}");
        process::exit(1);
    }
}
