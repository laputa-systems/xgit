//! URL rewriting for `url.<base>.insteadOf` and `url.<base>.pushInsteadOf`,
//! adapted from Grit's `url_rewrite.rs` and upstream `remote.c`.

use crate::config::Config;
use crate::Result;

struct Rewrite {
    base: Vec<u8>,
    instead_of: Vec<Vec<u8>>,
}

struct Rules {
    fetch: Vec<Rewrite>,
    push: Vec<Rewrite>,
}

fn load(config: &Config) -> Result<Rules> {
    let mut rules = Rules { fetch: Vec::new(), push: Vec::new() };
    for entry in config.entries() {
        let Some(rest) = entry.key.strip_prefix(b"url.") else {
            continue;
        };
        let (base, push) = if let Some(base) = rest.strip_suffix(b".insteadof") {
            (base, false)
        } else if let Some(base) = rest.strip_suffix(b".pushinsteadof") {
            (base, true)
        } else {
            continue;
        };
        if base.is_empty() {
            continue;
        }
        let value = entry.string()?.to_vec();
        let rewrites = if push { &mut rules.push } else { &mut rules.fetch };
        match rewrites.iter_mut().find(|rewrite| rewrite.base == base) {
            Some(rewrite) => rewrite.instead_of.push(value),
            None => rewrites.push(Rewrite { base: base.to_vec(), instead_of: vec![value] }),
        }
    }
    Ok(rules)
}

fn apply(rewrites: &[Rewrite], url: &[u8]) -> Option<Vec<u8>> {
    let mut best: Option<(&[u8], &[u8])> = None;
    for rewrite in rewrites {
        for prefix in &rewrite.instead_of {
            if !url.starts_with(prefix) {
                continue;
            }
            let better = match best {
                None => true,
                Some((_, current)) => prefix.len() > current.len(),
            };
            if better {
                best = Some((&rewrite.base, prefix));
            }
        }
    }
    best.map(|(base, prefix)| {
        let mut out = Vec::with_capacity(base.len() + url.len() - prefix.len());
        out.extend_from_slice(base);
        out.extend_from_slice(&url[prefix.len()..]);
        out
    })
}

/// Rewrites a fetch URL using `url.<base>.insteadOf`.
pub fn rewrite_fetch_url(config: &Config, url: &[u8]) -> Result<Vec<u8>> {
    let rules = load(config)?;
    Ok(apply(&rules.fetch, url).unwrap_or_else(|| url.to_vec()))
}

/// Rewrites a push URL, preferring `pushInsteadOf` and falling back to `insteadOf`.
pub fn rewrite_push_url(config: &Config, url: &[u8]) -> Result<Vec<u8>> {
    let rules = load(config)?;
    Ok(apply(&rules.push, url)
        .or_else(|| apply(&rules.fetch, url))
        .unwrap_or_else(|| url.to_vec()))
}

/// Rewrites an explicit `pushurl`, which uses only `insteadOf`.
pub fn rewrite_instead_of_url(config: &Config, url: &[u8]) -> Result<Vec<u8>> {
    rewrite_fetch_url(config, url)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::environment::Environment;

    fn load_config(pairs: &[&str]) -> Config {
        let mut environment = Environment::default();
        environment.set("GIT_CONFIG_NOSYSTEM", "1");
        environment.set("GIT_CONFIG_GLOBAL", "");
        for pair in pairs {
            let (name, value) = pair.split_once('=').expect("name=value");
            environment.push_config(name.as_bytes(), Some(value.as_bytes()));
        }
        Config::load(&environment, None).expect("config loads")
    }

    #[test]
    fn rewrites_longest_prefix_and_falls_back_to_the_original() {
        let config = load_config(&[
            "url.https://example.com/.insteadOf=gh:",
            "url.https://example.com/org/.insteadOf=gh:org/",
        ]);
        assert_eq!(
            rewrite_fetch_url(&config, b"gh:org/repo").expect("rewrite"),
            b"https://example.com/org/repo"
        );
        assert_eq!(
            rewrite_fetch_url(&config, b"gh:other").expect("rewrite"),
            b"https://example.com/other"
        );
        assert_eq!(
            rewrite_fetch_url(&config, b"https://plain/repo").expect("rewrite"),
            b"https://plain/repo"
        );
    }

    #[test]
    fn push_prefers_push_instead_of_and_explicit_pushurl_ignores_it() {
        let config = load_config(&[
            "url.base/.insteadOf=src:",
            "url.push/.pushInsteadOf=src:",
        ]);
        assert_eq!(
            rewrite_fetch_url(&config, b"src:x").expect("rewrite"),
            b"base/x"
        );
        assert_eq!(
            rewrite_push_url(&config, b"src:x").expect("rewrite"),
            b"push/x"
        );
        assert_eq!(
            rewrite_instead_of_url(&config, b"src:x").expect("rewrite"),
            b"base/x"
        );
        let only_fetch = load_config(&["url.base/.insteadOf=src:"]);
        assert_eq!(
            rewrite_push_url(&only_fetch, b"src:x").expect("rewrite"),
            b"base/x"
        );
    }

    #[test]
    fn groups_by_base_before_breaking_equal_length_ties() {
        let config = load_config(&[
            "url.first.insteadOf=x",
            "url.second.insteadOf=xyz",
            "url.first.insteadOf=xyz",
        ]);
        assert_eq!(
            rewrite_fetch_url(&config, b"xyz/a").expect("rewrite"),
            b"first/a"
        );
    }
}
