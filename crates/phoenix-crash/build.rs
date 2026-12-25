//! Refuses a mistyped `SUZAKU_SENTRY_DSN`, which would otherwise ship a release that silently
//! has no crash reports. Unset or blank is fine: the feature is then inert.

fn main() {
    println!("cargo:rerun-if-changed=build.rs");
    println!("cargo:rerun-if-env-changed=SUZAKU_SENTRY_DSN");
    let dsn = std::env::var("SUZAKU_SENTRY_DSN").unwrap_or_default();
    let dsn = dsn.trim();
    let valid = dsn.strip_prefix("https://").is_some_and(|rest| {
        rest.split_once('@').is_some_and(|(key, address)| {
            let key_ok = !key.is_empty() && key.bytes().all(|b| b.is_ascii_alphanumeric());
            let project = address.trim_end_matches('/').rsplit_once('/');
            key_ok
                && project.is_some_and(|(host, id)| {
                    !host.is_empty() && !id.is_empty() && id.bytes().all(|b| b.is_ascii_digit())
                })
        })
    });
    assert!(
        dsn.is_empty() || valid,
        "SUZAKU_SENTRY_DSN is not a Sentry DSN (https://<key>@<host>/<project number>)"
    );
}
