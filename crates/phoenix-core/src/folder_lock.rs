//! Canonical Eagle folder password lock verification, Argon2id parameter policy, and
//! protected folder hierarchy / chain-relock helpers shared across `phoenix-desktop` and
//! `phoenixd`.

use std::collections::{HashMap, HashSet};
use std::fmt;
use std::hash::{Hash, Hasher};

use argon2::password_hash::{PasswordHash, PasswordVerifier as _};
use sha2::Digest as _;

use crate::FolderId;

/// Fixed-size, constant-time-comparable SHA-256 fingerprint of a folder's raw password verifier.
///
/// Binding active folder-unlock grants to this fingerprint ensures that rotating, changing,
/// clearing, or re-setting a folder's password immediately invalidates any prior unlock grant
/// without retaining raw verifiers inside session maps.
#[derive(Clone, Copy)]
pub struct VerifierFingerprint([u8; 32]);

impl VerifierFingerprint {
    /// Computes the canonical fingerprint for a folder's raw `password` verifier string
    /// (Argon2id PHC string, 64-char SHA-256 hex digest, or legacy plaintext).
    pub fn from_verifier(verifier: &str) -> Self {
        let mut hasher = sha2::Sha256::new();
        hasher.update(b"suzaku-folder-verifier-fp-v1\0");
        hasher.update(verifier.as_bytes());
        Self(hasher.finalize().into())
    }

    /// Raw 32-byte digest suitable for hashing into cache/ETag validators.
    pub fn as_bytes(&self) -> &[u8; 32] {
        &self.0
    }
}

impl PartialEq for VerifierFingerprint {
    fn eq(&self, other: &Self) -> bool {
        self.0
            .iter()
            .zip(other.0.iter())
            .fold(0u8, |acc, (a, b)| acc | (a ^ b))
            == 0
    }
}

impl Eq for VerifierFingerprint {}

impl Hash for VerifierFingerprint {
    fn hash<H: Hasher>(&self, state: &mut H) {
        self.0.hash(state);
    }
}

impl fmt::Debug for VerifierFingerprint {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("VerifierFingerprint([redacted])")
    }
}

/// Returns the subset of `grants` whose bound [`VerifierFingerprint`] still matches the folder's
/// current verifier fingerprint in `current_verifiers`.
///
/// Fails closed: any folder whose password was rotated, changed, or cleared (missing from
/// `current_verifiers`) is excluded.
pub fn valid_unlocked_folders(
    grants: &HashMap<FolderId, VerifierFingerprint>,
    current_verifiers: &HashMap<FolderId, VerifierFingerprint>,
) -> HashSet<FolderId> {
    if grants.is_empty() || current_verifiers.is_empty() {
        return HashSet::new();
    }
    grants
        .iter()
        .filter_map(|(&fid, &grant_fp)| {
            current_verifiers
                .get(&fid)
                .filter(|&&cur_fp| cur_fp == grant_fp)
                .map(|_| fid)
        })
        .collect()
}

/// Smallest Argon2id memory cost (KiB) accepted for folder password verifiers: 1 MiB.
pub const FOLDER_ARGON2_MIN_M_COST_KIB: u32 = 1024;
/// Largest Argon2id memory cost (KiB) accepted for folder password verifiers: 256 MiB.
pub const FOLDER_ARGON2_MAX_M_COST_KIB: u32 = 256 * 1024;
/// Fewest Argon2id passes accepted for folder password verifiers.
pub const FOLDER_ARGON2_MIN_T_COST: u32 = 1;
/// Most Argon2id passes accepted for folder password verifiers.
pub const FOLDER_ARGON2_MAX_T_COST: u32 = 12;
/// Fewest Argon2id lanes accepted for folder password verifiers.
pub const FOLDER_ARGON2_MIN_P_COST: u32 = 1;
/// Most Argon2id lanes accepted for folder password verifiers.
pub const FOLDER_ARGON2_MAX_P_COST: u32 = 8;

/// Whether `verifier` uses an Argon2 PHC string format (`$argon2...`).
pub fn is_argon2_verifier(verifier: &str) -> bool {
    verifier.starts_with("$argon2")
}

/// Checks whether Argon2 `params` lie within `min_m_kib..=256 MiB`, `min_t..=12`, and `1..=8`
/// lanes. Shared by both folder password locks and desktop's window lock.
pub fn argon2_params_in_bounds(params: &argon2::Params, min_m_kib: u32, min_t: u32) -> bool {
    (min_m_kib..=FOLDER_ARGON2_MAX_M_COST_KIB).contains(&params.m_cost())
        && (min_t..=FOLDER_ARGON2_MAX_T_COST).contains(&params.t_cost())
        && (FOLDER_ARGON2_MIN_P_COST..=FOLDER_ARGON2_MAX_P_COST).contains(&params.p_cost())
}

/// Canonical Argon2id parameter policy for folder password verifiers across desktop and daemon:
/// memory in `1 MiB..=256 MiB`, iterations in `1..=12`, parallelism in `1..=8`.
pub fn folder_argon2_params_in_bounds(params: &argon2::Params) -> bool {
    argon2_params_in_bounds(
        params,
        FOLDER_ARGON2_MIN_M_COST_KIB,
        FOLDER_ARGON2_MIN_T_COST,
    )
}

/// Verifies `candidate` against an Eagle folder `password` verifier (Argon2id PHC string,
/// 64-character SHA-256 hex digest, or legacy plaintext).
///
/// - Argon2 PHC verifiers must pass [`folder_argon2_params_in_bounds`] before any Argon2 memory
///   allocation occurs; malformed or crafted PHC strings return `false` without panicking.
/// - 64-character ASCII hex verifiers are checked strictly as SHA-256 digests using constant-time
///   case-insensitive comparison so pasting a raw digest string never unlocks as plaintext.
/// - Legacy plaintext verifiers use constant-time byte comparison.
pub fn verify_folder_password(verifier: &str, candidate: &str) -> bool {
    if verifier.is_empty() || candidate.is_empty() {
        return false;
    }
    if is_argon2_verifier(verifier) {
        if verifier.len() > 512 {
            return false;
        }
        let Ok(parsed) = PasswordHash::new(verifier) else {
            return false;
        };
        let Ok(params) = argon2::Params::try_from(&parsed) else {
            return false;
        };
        if !folder_argon2_params_in_bounds(&params) {
            return false;
        }
        return argon2::Argon2::default()
            .verify_password(candidate.as_bytes(), &parsed)
            .is_ok();
    }
    if verifier.len() == 64 && verifier.bytes().all(|b| b.is_ascii_hexdigit()) {
        let digest = sha2::Sha256::digest(candidate.as_bytes());
        let mut hex = [0u8; 64];
        const HEX: &[u8; 16] = b"0123456789abcdef";
        for (i, &byte) in digest.iter().enumerate() {
            hex[i * 2] = HEX[(byte >> 4) as usize];
            hex[i * 2 + 1] = HEX[(byte & 0x0f) as usize];
        }
        return hex
            .iter()
            .zip(verifier.as_bytes())
            .fold(0u8, |acc, (a, b)| acc | (*a ^ b.to_ascii_lowercase()))
            == 0;
    }
    verifier.len() == candidate.len()
        && verifier
            .as_bytes()
            .iter()
            .zip(candidate.as_bytes())
            .fold(0u8, |acc, (a, b)| acc | (a ^ b))
            == 0
}

/// Computes the protected ancestor chain (ordered outermost-to-innermost) for every folder in
/// `parents` that is directly in `direct_protected` or descends from one.
///
/// Cycle-safe: cyclic `parent_id` graphs terminate without looping infinitely.
pub fn build_protected_chains(
    parents: &HashMap<FolderId, Option<FolderId>>,
    direct_protected: &HashSet<FolderId>,
) -> HashMap<FolderId, Vec<FolderId>> {
    let mut protected_chains = HashMap::new();
    if direct_protected.is_empty() {
        return protected_chains;
    }
    let mut seen = HashSet::new();
    let mut chain = Vec::new();
    for &fid in parents.keys() {
        seen.clear();
        chain.clear();
        let mut cur = Some(fid);
        while let Some(cid) = cur {
            if !seen.insert(cid) {
                break;
            }
            if direct_protected.contains(&cid) {
                chain.push(cid);
            }
            cur = parents.get(&cid).copied().flatten();
        }
        if !chain.is_empty() {
            chain.reverse();
            protected_chains.insert(fid, chain.clone());
        }
    }
    protected_chains
}

/// Outermost protected folder in `folder_id`'s chain that is not currently in `unlocked`.
pub fn blocking_locked_folder(
    protected_chains: &HashMap<FolderId, Vec<FolderId>>,
    folder_id: FolderId,
    unlocked: &HashSet<FolderId>,
) -> Option<FolderId> {
    let chain = protected_chains.get(&folder_id)?;
    chain.iter().copied().find(|fid| !unlocked.contains(fid))
}

/// Resolves which directly-protected folder verifier should be checked when unlocking `folder_id`:
/// the outermost still-locked folder in its chain, or the innermost protected folder if the whole
/// chain is already unlocked (`None` when `folder_id` is not protected).
pub fn resolve_unlock_target(
    protected_chains: &HashMap<FolderId, Vec<FolderId>>,
    folder_id: FolderId,
    unlocked: &HashSet<FolderId>,
) -> Option<FolderId> {
    let chain = protected_chains.get(&folder_id)?;
    chain
        .iter()
        .copied()
        .find(|fid| !unlocked.contains(fid))
        .or_else(|| chain.last().copied())
}

/// Whether `folder_id` is password-protected (directly or via an ancestor) AND currently unlocked
/// (every protected folder in its chain is in `unlocked`).
pub fn is_folder_unlocked_protected(
    protected_chains: &HashMap<FolderId, Vec<FolderId>>,
    folder_id: FolderId,
    unlocked: &HashSet<FolderId>,
) -> bool {
    protected_chains
        .get(&folder_id)
        .is_some_and(|chain| !chain.is_empty() && chain.iter().all(|fid| unlocked.contains(fid)))
}

/// Sorted ids of every protected folder (and protected descendant) that has at least one locked
/// folder in its chain.
pub fn locked_folder_ids(
    protected_chains: &HashMap<FolderId, Vec<FolderId>>,
    unlocked: &HashSet<FolderId>,
) -> Vec<FolderId> {
    let mut locked: Vec<FolderId> = protected_chains
        .iter()
        .filter_map(|(&fid, chain)| {
            chain
                .iter()
                .any(|ancestor| !unlocked.contains(ancestor))
                .then_some(fid)
        })
        .collect();
    locked.sort_unstable_by_key(|f| f.0);
    locked
}

/// Resolves every directly-protected folder ID that must be removed from the unlocked set when
/// re-locking `folder_id`:
/// - `folder_id` itself (if directly protected),
/// - every protected ancestor in `folder_id`'s chain up to the root, and
/// - every nested directly-protected descendant under any of those locked folder(s).
///
/// Returns an empty `Vec` if `folder_id` is not protected. Output is sorted by `FolderId`.
pub fn chain_relock_targets(
    protected_chains: &HashMap<FolderId, Vec<FolderId>>,
    direct_protected: &HashSet<FolderId>,
    folder_id: FolderId,
) -> Vec<FolderId> {
    let Some(chain) = protected_chains.get(&folder_id) else {
        return Vec::new();
    };
    if chain.is_empty() {
        return Vec::new();
    }
    let chain_set: HashSet<FolderId> = chain.iter().copied().collect();
    let mut targets: Vec<FolderId> = direct_protected
        .iter()
        .copied()
        .filter(|fid| {
            chain_set.contains(fid)
                || protected_chains
                    .get(fid)
                    .is_some_and(|fchain| fchain.iter().any(|anc| chain_set.contains(anc)))
        })
        .collect();
    targets.sort_unstable_by_key(|f| f.0);
    targets
}

#[cfg(test)]
mod tests {
    use argon2::password_hash::{PasswordHasher as _, SaltString};
    use argon2::{Algorithm, Argon2, Params, Version};

    use super::*;

    fn hash_with(password: &str, m_kib: u32, t: u32, p: u32) -> String {
        let salt = SaltString::from_b64("c2FsdHlzYWx0eXNhbHQ").expect("salt");
        let params = Params::new(m_kib, t, p, None).expect("argon2 params");
        Argon2::new(Algorithm::Argon2id, Version::V0x13, params)
            .hash_password(password.as_bytes(), &salt)
            .expect("hash password")
            .to_string()
    }

    #[test]
    fn argon2_bounds_enforce_1_to_256_mib_and_safe_t_p() {
        // Below 1 MiB rejected (both parameter check and full verify).
        let below_floor = Params::new(512, 2, 1, None).unwrap();
        assert!(!folder_argon2_params_in_bounds(&below_floor));
        let below_floor_hash = hash_with("secret", 512, 2, 1);
        assert!(!verify_folder_password(&below_floor_hash, "secret"));

        let just_below = Params::new(FOLDER_ARGON2_MIN_M_COST_KIB - 1, 2, 1, None).unwrap();
        assert!(!folder_argon2_params_in_bounds(&just_below));
        let just_below_hash = hash_with("secret", FOLDER_ARGON2_MIN_M_COST_KIB - 1, 2, 1);
        assert!(!verify_folder_password(&just_below_hash, "secret"));

        // Exact lower bound (1 MiB, t=1, p=1) accepted.
        let at_floor = Params::new(FOLDER_ARGON2_MIN_M_COST_KIB, 1, 1, None).unwrap();
        assert!(folder_argon2_params_in_bounds(&at_floor));
        let at_floor_hash = hash_with("secret", FOLDER_ARGON2_MIN_M_COST_KIB, 1, 1);
        assert!(verify_folder_password(&at_floor_hash, "secret"));
        assert!(!verify_folder_password(&at_floor_hash, "wrong"));

        // Mid-range > 64 MiB (128 MiB — previously rejected by daemon!) accepted.
        let mid_128 = Params::new(128 * 1024, 1, 1, None).unwrap();
        assert!(folder_argon2_params_in_bounds(&mid_128));
        let mid_128_hash = hash_with("vault-128", 128 * 1024, 1, 1);
        assert!(verify_folder_password(&mid_128_hash, "vault-128"));
        assert!(!verify_folder_password(&mid_128_hash, "wrong"));

        // Exact upper bound (256 MiB, t=12, p=8) accepted by bounds check.
        let at_cap = Params::new(
            FOLDER_ARGON2_MAX_M_COST_KIB,
            FOLDER_ARGON2_MAX_T_COST,
            FOLDER_ARGON2_MAX_P_COST,
            None,
        )
        .unwrap();
        assert!(folder_argon2_params_in_bounds(&at_cap));

        // Above 256 MiB rejected before allocating.
        let above_cap = Params::new(FOLDER_ARGON2_MAX_M_COST_KIB + 1, 1, 1, None).unwrap();
        assert!(!folder_argon2_params_in_bounds(&above_cap));
        let crafted_over_cap = format!(
            "$argon2id$v=19$m={},t=1,p=1$c2FsdHlzYWx0eXNhbHQ$aGFzaGhhc2hoYXNoaGFzaGhhc2hoYXNoaGFzaGhh",
            FOLDER_ARGON2_MAX_M_COST_KIB + 8
        );
        assert!(!verify_folder_password(&crafted_over_cap, "secret"));

        // Excessive t_cost / p_cost rejected.
        assert!(!folder_argon2_params_in_bounds(
            &Params::new(1024, FOLDER_ARGON2_MAX_T_COST + 1, 1, None).unwrap()
        ));
        assert!(!folder_argon2_params_in_bounds(
            &Params::new(1024, 1, FOLDER_ARGON2_MAX_P_COST + 1, None).unwrap()
        ));
    }

    #[test]
    fn malformed_and_crafted_phc_strings_never_panic() {
        for crafted in [
            "",
            "$argon2",
            "$argon2id$",
            "$argon2id$v=99$m=1024,t=1,p=1$c2FsdHlzYWx0eXNhbHQ$aGFzaA",
            "$argon2id$v=19$m=4194304,t=2,p=1$c29tZXNhbHRzYWx0$aGFzaGhhc2hoYXNoaGFzaGhhc2hoYXNoaGFzaGhh",
            "$argon2id$v=19$m=0,t=0,p=0$c2FsdA$aGFzaA",
            "$argon2id$v=19$m=1024,t=13,p=1$c2FsdHlzYWx0eXNhbHQ$aGFzaA",
            "$argon2id$v=19$m=1024,t=1,p=9$c2FsdHlzYWx0eXNhbHQ$aGFzaA",
            "$argon2id$v=19$m=notanumber,t=1,p=1$c2FsdA$aGFzaA",
            "$argon2unknown$v=19$m=1024,t=1,p=1$c2FsdA$aGFzaA",
            "$argon2id$v=19$m=1024,t=1,p=1$!!!not-b64!!!$!!!",
        ] {
            assert!(
                !verify_folder_password(crafted, "secret"),
                "crafted PHC should fail closed: {crafted:?}"
            );
        }
        assert!(!verify_folder_password("secret", ""));
        let oversized = format!("$argon2id$v=19$m=1024,t=1,p=1${}", "A".repeat(600));
        assert!(!verify_folder_password(&oversized, "secret"));
    }

    #[test]
    fn sha256_and_plaintext_verifiers_behave_consistently() {
        let digest = sha2::Sha256::digest(b"my-pass");
        let hex: String = digest.iter().map(|b| format!("{b:02x}")).collect();
        assert!(verify_folder_password(&hex, "my-pass"));
        assert!(verify_folder_password(&hex.to_ascii_uppercase(), "my-pass"));
        assert!(!verify_folder_password(&hex, &hex));
        assert!(!verify_folder_password(&hex, "wrong"));

        assert!(verify_folder_password("plain-secret", "plain-secret"));
        assert!(!verify_folder_password("plain-secret", "plain-secre"));
        assert!(!verify_folder_password("plain-secret", "plain-secret!"));
    }

    #[test]
    fn protected_chains_and_chain_relock_handle_nested_and_cyclic_trees() {
        // 1 (vault) -> 2 (plain) -> 3 (nested vault) -> 4 (plain)
        //           -> 5 (sibling nested vault)
        // 6 (unrelated vault), 7 (public)
        let parents = HashMap::from([
            (FolderId(1), None),
            (FolderId(2), Some(FolderId(1))),
            (FolderId(3), Some(FolderId(2))),
            (FolderId(4), Some(FolderId(3))),
            (FolderId(5), Some(FolderId(1))),
            (FolderId(6), None),
            (FolderId(7), None),
        ]);
        let direct = HashSet::from([FolderId(1), FolderId(3), FolderId(5), FolderId(6)]);
        let chains = build_protected_chains(&parents, &direct);

        assert_eq!(chains.get(&FolderId(1)), Some(&vec![FolderId(1)]));
        assert_eq!(chains.get(&FolderId(2)), Some(&vec![FolderId(1)]));
        assert_eq!(
            chains.get(&FolderId(3)),
            Some(&vec![FolderId(1), FolderId(3)])
        );
        assert_eq!(
            chains.get(&FolderId(4)),
            Some(&vec![FolderId(1), FolderId(3)])
        );
        assert_eq!(
            chains.get(&FolderId(5)),
            Some(&vec![FolderId(1), FolderId(5)])
        );
        assert_eq!(chains.get(&FolderId(6)), Some(&vec![FolderId(6)]));
        assert!(!chains.contains_key(&FolderId(7)));

        // Unlocking 1 leaves 3 and 5 still blocked on themselves, while 1 and 2 are unlocked.
        let unlocked_1 = HashSet::from([FolderId(1)]);
        assert!(is_folder_unlocked_protected(
            &chains,
            FolderId(1),
            &unlocked_1
        ));
        assert!(is_folder_unlocked_protected(
            &chains,
            FolderId(2),
            &unlocked_1
        ));
        assert!(!is_folder_unlocked_protected(
            &chains,
            FolderId(3),
            &unlocked_1
        ));
        assert_eq!(
            blocking_locked_folder(&chains, FolderId(4), &unlocked_1),
            Some(FolderId(3))
        );
        assert_eq!(
            locked_folder_ids(&chains, &unlocked_1),
            vec![FolderId(3), FolderId(4), FolderId(5), FolderId(6)]
        );

        // Chain relock from plain subfolder 2 re-locks ancestor 1 and nested child vaults 3 & 5,
        // without touching unrelated vault 6.
        assert_eq!(
            chain_relock_targets(&chains, &direct, FolderId(2)),
            vec![FolderId(1), FolderId(3), FolderId(5)]
        );
        assert_eq!(
            chain_relock_targets(&chains, &direct, FolderId(4)),
            vec![FolderId(1), FolderId(3), FolderId(5)]
        );
        assert_eq!(
            chain_relock_targets(&chains, &direct, FolderId(6)),
            vec![FolderId(6)]
        );
        assert!(chain_relock_targets(&chains, &direct, FolderId(7)).is_empty());

        // Cyclic parent_id graph terminates cleanly.
        let cyclic_parents = HashMap::from([
            (FolderId(10), Some(FolderId(11))),
            (FolderId(11), Some(FolderId(10))),
        ]);
        let cyclic_direct = HashSet::from([FolderId(10)]);
        let cyclic_chains = build_protected_chains(&cyclic_parents, &cyclic_direct);
        assert_eq!(cyclic_chains.get(&FolderId(10)), Some(&vec![FolderId(10)]));
        assert_eq!(cyclic_chains.get(&FolderId(11)), Some(&vec![FolderId(10)]));
    }

    #[test]
    fn verifier_fingerprint_and_valid_unlocked_folders_fail_closed_on_rotation_or_clear() {
        let fp_old = VerifierFingerprint::from_verifier("secret-v1");
        let fp_same = VerifierFingerprint::from_verifier("secret-v1");
        let fp_new = VerifierFingerprint::from_verifier("secret-v2");
        assert_eq!(fp_old, fp_same);
        assert_ne!(fp_old, fp_new);
        assert_eq!(format!("{fp_old:?}"), "VerifierFingerprint([redacted])");

        let fp_other = VerifierFingerprint::from_verifier("other-vault");
        let grants = HashMap::from([(FolderId(1), fp_old), (FolderId(2), fp_other)]);

        // Matching verifiers keep both folders unlocked.
        let current_matching = HashMap::from([(FolderId(1), fp_old), (FolderId(2), fp_other)]);
        assert_eq!(
            valid_unlocked_folders(&grants, &current_matching),
            HashSet::from([FolderId(1), FolderId(2)])
        );

        // Rotating folder 1's password immediately invalidates folder 1 while keeping folder 2.
        let current_rotated = HashMap::from([(FolderId(1), fp_new), (FolderId(2), fp_other)]);
        assert_eq!(
            valid_unlocked_folders(&grants, &current_rotated),
            HashSet::from([FolderId(2)])
        );

        // Clearing folder 1's password excludes it from valid unlocked grants.
        let current_cleared = HashMap::from([(FolderId(2), fp_other)]);
        assert_eq!(
            valid_unlocked_folders(&grants, &current_cleared),
            HashSet::from([FolderId(2)])
        );

        // Argon2 re-hash of the same plaintext with a fresh salt changes the verifier fingerprint.
        let salt_a = SaltString::from_b64("c2FsdHlzYWx0eXNhbHQ").expect("salt a");
        let salt_b = SaltString::from_b64("YW5vdGhlcnNhbHRzYWx0").expect("salt b");
        let params = Params::new(FOLDER_ARGON2_MIN_M_COST_KIB, 1, 1, None).expect("params");
        let argon2 = Argon2::new(Algorithm::Argon2id, Version::V0x13, params);
        let phc_a = argon2
            .hash_password(b"same-pass", &salt_a)
            .unwrap()
            .to_string();
        let phc_b = argon2
            .hash_password(b"same-pass", &salt_b)
            .unwrap()
            .to_string();
        assert_ne!(
            VerifierFingerprint::from_verifier(&phc_a),
            VerifierFingerprint::from_verifier(&phc_b)
        );
    }
}
