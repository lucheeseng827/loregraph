//! **Peer-safe scrubbing** — what a bundle loses on its way to someone else.
//!
//! A store keeps everything it was given, because it is yours. A bundle you hand to a peer is
//! not, and 0.3.0's manifest said so plainly: content was secret-redacted on ingest, "but a bundle
//! still carries real decisions and real file paths". This module is what `lore export --share`
//! runs over every field that travels, so the copy that leaves is safe to send and the original is
//! untouched.
//!
//! ## What it removes
//!
//! | Kind | How it is found | Becomes |
//! |---|---|---|
//! | secrets | the ingest rules in [`crate::redact`], re-applied — a store indexed by an older `lore` had fewer of them | `<redacted:kind:…>` |
//! | credentials in a URL | `scheme://user:pass@` | `scheme://<pii:url_credentials:…>@` |
//! | email addresses | `local@domain.tld` (except the `git@` of an SSH remote, and `noreply@`) | `<pii:email:…>` |
//! | home directories | `/home/<u>/`, `/Users/<u>/`, `C:\Users\<u>\` | `~/` |
//! | the usernames those reveal | learned from the paths above, then removed **wherever they appear** | `user-…` |
//! | people | commit authors, and anyone named as `Name <address>` (git's `Co-authored-by`, `Signed-off-by`, `Reviewed-by` trailers); a full name is also removed from prose | `person-…` |
//! | IP addresses | IPv4 and IPv6, except loopback and unspecified | `<pii:ip:…>` |
//! | phone numbers | international form only (`+` and a country code) | `<pii:phone:…>` |
//!
//! ## Why the tokens are keyed
//!
//! Ingest redaction marks a secret with an *unkeyed* hash, which is right for a secret: a 40-character
//! random key cannot be guessed back from its hash. A person's email can. Given an unkeyed hash of
//! `alice@acme.com`, anyone with a guess can hash it and compare, so the "redaction" would answer
//! the question it exists to hide. Every token and pseudonym here is a **keyed** BLAKE3 hash under
//! a per-share secret that never enters the bundle: stable within one bundle (the same address is
//! the same token everywhere, so the graph still reads as a graph) and useless outside it.
//!
//! The same goes for node ids. An id is an unkeyed hash of a node's identity, and identities embed
//! absolute paths and names (a repo is identified by its root, a person by their name), so a bundle
//! that rewrote every label would still carry a checkable hash of each one in its ids. A shared
//! bundle's ids are re-keyed too — see [`Scrubber::rekey`].
//!
//! ## What it cannot do, said plainly
//!
//! Patterns find shapes, not meaning. A colleague mentioned by first name in a chat, a customer
//! named in a decision, a project codename, an internal hostname: none of those has a shape, and
//! none is removed. Single-word author names ("Claude", a bot account) are pseudonymized where they
//! are an author, but not hunted through prose, because the same word is ordinary text far more
//! often than it is a reference to that person. The bundle carries this warning in its manifest.

use std::collections::BTreeMap;
use std::sync::OnceLock;

use regex::Regex;

use crate::model::NodeId;

/// The scrubbing rules, as a version a reader can check. Bump when what is removed changes.
///
/// - `share-v1` (0.4.0): secrets, emails, URL credentials, IPs, international phones, home
///   directories and the usernames they reveal, commit authors and `Name <address>`.
/// - `share-v2` (0.4.1): also the owner in `github.com/<owner>/…` (GitLab, Bitbucket, Codeberg
///   too), wherever else that handle appears.
pub const PROFILE: &str = "share-v2";

/// What a recipient should know before trusting a shared bundle to be clean. Carried in the
/// manifest of every shared bundle.
pub const RESIDUAL_RISK: &str = "Scrubbed for sharing by pattern: secrets, emails, URL credentials, \
IP addresses, international phone numbers, home directories and the usernames they reveal, \
commit authors, and the owners in GitHub/GitLab/Bitbucket/Codeberg links (so those links no longer \
resolve; repository names are kept) were removed or pseudonymized. Names and identifiers in free-form prose that have \
no recognisable shape (a first name, a customer, a codename, an internal hostname) were not. \
A trained intent head, if included, was fitted on the unscrubbed queries. Read it before \
forwarding it further.";

/// Usernames too generic to hunt through prose: removing every "user" or "dev" from a graph would
/// destroy its text and protect nobody. They are still taken out of the paths they appear in.
const GENERIC_USERS: &[&str] = &[
    "root", "user", "users", "admin", "administrator", "ubuntu", "debian", "runner", "vscode",
    "node", "app", "dev", "test", "home", "ec2-user", "codespace", "codespaces", "builder", "ci",
    "jenkins", "docker", "git", "www-data", "nobody", "guest", "default", "public", "shared",
];

/// Path segments each forge serves in the owner position that name no owner
/// (`github.com/orgs/…`, `gitlab.com/explore`). Per host: a word one forge reserves is an
/// ordinary account name on another, and must be pseudonymized there.
fn is_forge_page(host: &str, seg: &str) -> bool {
    const GITHUB: &[&str] = &[
        "orgs", "settings", "features", "about", "marketplace", "sponsors", "topics", "apps",
        "login", "join", "explore", "notifications", "pricing", "enterprise", "security", "site",
        "collections", "trending", "search",
    ];
    const GITLAB: &[&str] =
        &["explore", "help", "users", "groups", "dashboard", "search", "projects", "admin"];
    const BITBUCKET: &[&str] = &["account", "dashboard", "product", "site"];
    const CODEBERG: &[&str] = &["explore", "user", "org", "admin", "notifications"];
    let pages = match host.to_ascii_lowercase().as_str() {
        "github.com" => GITHUB,
        "gitlab.com" => GITLAB,
        "bitbucket.org" => BITBUCKET,
        "codeberg.org" => CODEBERG,
        _ => return false,
    };
    pages.contains(&seg)
}

/// Where the owner sits in a [`forge_re`] match, relative to the match's start. A URL
/// (`https://github.com:443/alice/…`) may carry a port before its path; an SCP-style remote
/// (`git@github.com:alice/…`) puts the owner straight after the colon, and its owner may be all
/// digits — so without a scheme, what the pattern read as `:port/` is the owner.
fn forge_owner_span(c: &regex::Captures) -> (usize, usize) {
    let base = c.get(0).map_or(0, |m| m.start());
    let sep = &c["sep"];
    let m = c.name("sep").expect("sep is not optional");
    if c.name("scheme").is_none() && sep.len() > 1 {
        (m.start() + 1 - base, m.end() - 1 - base)
    } else {
        let o = c.name("owner").expect("owner is not optional");
        (o.start() - base, o.end() - base)
    }
}

/// Removes PII from everything a shared bundle carries. One per share: its key is the bundle's.
pub struct Scrubber {
    key: [u8; 32],
    /// Names learned from the graph (full author names, usernames from home paths), lowercased,
    /// each with the pseudonym that replaces it. Compiled into one alternation by [`Self::seal`].
    learned: BTreeMap<String, String>,
    learned_re: Option<Regex>,
    /// Forge account handles learned from links, each with its pseudonym. Kept apart from
    /// `learned`: an owner is as often an organisation with an ordinary name (`google`, `pkg`) as
    /// a person, so it is replaced where it is shaped as a handle — in a link and in an
    /// `@mention` — and not hunted through prose as a bare word.
    owners: BTreeMap<String, String>,
    owners_re: Option<Regex>,
    counts: BTreeMap<String, usize>,
}

impl Scrubber {
    /// A scrubber under `key`. Callers that do not need repeatable output want [`Self::random`].
    pub fn new(key: [u8; 32]) -> Self {
        Scrubber {
            key,
            learned: BTreeMap::new(),
            learned_re: None,
            owners: BTreeMap::new(),
            owners_re: None,
            counts: BTreeMap::new(),
        }
    }

    /// A scrubber under a fresh random key: two shares of the same graph share no token.
    pub fn random() -> anyhow::Result<Self> {
        let mut key = [0u8; 32];
        getrandom::fill(&mut key).map_err(|e| anyhow::anyhow!("no OS randomness for a share key: {e}"))?;
        Ok(Self::new(key))
    }

    /// How many of each kind were removed so far — the manifest's account of the share.
    pub fn counts(&self) -> &BTreeMap<String, usize> {
        &self.counts
    }

    fn hit(&mut self, kind: &str, n: usize) {
        if n > 0 {
            *self.counts.entry(kind.to_string()).or_default() += n;
        }
    }

    /// Twelve hex characters (48 bits) of `BLAKE3_keyed(key, kind ‖ 0 ‖ value)`. Wide enough that
    /// two people in one graph do not collide into one pseudonym (birthday bound ~16M, where 32 bits
    /// gave ~65k), short enough to read.
    fn mac(&self, kind: &str, value: &str) -> String {
        let mut h = blake3::Hasher::new_keyed(&self.key);
        h.update(kind.as_bytes());
        h.update(&[0]);
        h.update(value.as_bytes());
        h.finalize().as_bytes()[..6].iter().map(|b| format!("{b:02x}")).collect()
    }

    /// `<pii:kind:mac>` — the marker left where something was removed.
    pub fn token(&self, kind: &str, value: &str) -> String {
        format!("<pii:{kind}:{}>", self.mac(kind, value))
    }

    /// Record that a whole field of `kind` was dropped (a transcript path), for the manifest.
    pub fn note_removed(&mut self, kind: &str) {
        self.hit(kind, 1);
    }

    /// `kind-mac`: a stand-in for an identifier that has no PII shape but still names something on
    /// the exporter's machine (a session id that is a transcript's file name). Counted as `kind_id`.
    pub fn pseudonym(&mut self, kind: &str, value: &str) -> String {
        self.hit(&format!("{kind}_id"), 1);
        format!("{kind}-{}", self.mac(kind, value))
    }

    /// The pseudonym for a person: `person-mac`, the same for every spelling that differs only in
    /// case or surrounding space.
    pub fn person(&mut self, name: &str) -> String {
        let norm = norm_name(name);
        self.hit("person", 1);
        format!("person-{}", self.mac("person", &norm))
    }

    /// Re-key a node id: `BLAKE3_keyed(key, "id" ‖ 0 ‖ id)[..16]`. A bijection in practice (a
    /// 128-bit collision), so every edge still joins the two nodes it joined, and nothing outside
    /// the share can map an id back to the identity it was hashed from.
    pub fn rekey(&self, id: NodeId) -> NodeId {
        let mut h = blake3::Hasher::new_keyed(&self.key);
        h.update(b"id\0");
        h.update(&id.to_be_bytes());
        let mut b = [0u8; 16];
        b.copy_from_slice(&h.finalize().as_bytes()[..16]);
        u128::from_be_bytes(b)
    }

    /// Learn a commit author. Every author is pseudonymized where they appear as an author; a
    /// **full** name (two words or more) is also removed from prose, where a single word is far
    /// more often ordinary text than a reference to that person.
    pub fn learn_person(&mut self, name: &str) {
        let norm = norm_name(name);
        if norm.split_whitespace().count() >= 2 && norm.len() >= 5 {
            let p = format!("person-{}", self.mac("person", &norm));
            self.learned.insert(norm, p);
        }
    }

    /// Learn everything `s` gives away: the usernames in its home paths and the people it names as
    /// `Name <address>`.
    pub fn learn(&mut self, s: &str) {
        self.learn_paths(s);
        for c in name_addr_re().captures_iter(s) {
            self.learn_person(&c["name"]);
        }
        self.learn_forge_owners(s);
    }

    /// Learn the account handles that forge links reveal (`github.com/<owner>/…`), so the same
    /// handle is also replaced where it is `@mentioned`.
    pub fn learn_forge_owners(&mut self, s: &str) {
        for c in forge_re().captures_iter(s) {
            let (a, b) = forge_owner_span(&c);
            let owner = c[0][a..b].trim_end_matches('.').to_lowercase();
            if !owner.is_empty() && !is_forge_page(&c["host"], &owner) {
                let p = format!("owner-{}", self.mac("owner", &owner));
                self.owners.insert(owner, p);
            }
        }
    }

    /// Learn the usernames that home-directory paths in `s` reveal, so they are removed wherever
    /// else they appear — a shell prompt, a hostname, a sentence.
    pub fn learn_paths(&mut self, s: &str) {
        for c in home_re().captures_iter(s) {
            if let Some(u) = c.name("u") {
                let u = u.as_str().to_lowercase();
                if u.len() >= 3 && !GENERIC_USERS.contains(&u.as_str()) {
                    let p = format!("user-{}", self.mac("user", &u));
                    self.learned.insert(u, p);
                }
            }
        }
    }

    /// Finish learning: compile what was learned into one matcher. Call once, before [`Self::text`].
    ///
    /// Fails closed: a share whose names cannot be hunted is refused rather than written under a
    /// profile that claims they were.
    pub fn seal(&mut self) -> anyhow::Result<()> {
        if !self.owners.is_empty() {
            let mut hs: Vec<&String> = self.owners.keys().collect();
            hs.sort_by_key(|h| std::cmp::Reverse(h.len()));
            let alt = hs.iter().map(|h| regex::escape(h)).collect::<Vec<_>>().join("|");
            // `@handle`; where it ends is checked by `text` without consuming the next
            // character, so `@alice@alice` is two mentions and `@alice-dev` is not `@alice`.
            let re = regex::RegexBuilder::new(&format!(r"(?i)@(?P<h>{alt})"))
                .size_limit(256 << 20)
                .build()
                .map_err(|e| anyhow::anyhow!("cannot build the matcher for {} forge handles, so the share was not written: {e}", self.owners.len()))?;
            self.owners_re = Some(re);
        }
        if self.learned.is_empty() {
            return Ok(());
        }
        // Longest first, so "alice smith" is matched before "alice" would be.
        let mut names: Vec<&String> = self.learned.keys().collect();
        names.sort_by_key(|n| std::cmp::Reverse(n.len()));
        let alt = names.iter().map(|n| name_pattern(n)).collect::<Vec<_>>().join("|");
        let re = regex::RegexBuilder::new(&format!("(?i)(?:{alt})"))
            .size_limit(256 << 20)
            .build()
            .map_err(|e| {
                anyhow::anyhow!(
                    "cannot build the matcher for the {} names and usernames to remove, so the \
                     share was not written: {e}",
                    self.learned.len()
                )
            })?;
        self.learned_re = Some(re);
        Ok(())
    }

    /// Everything removable from a piece of text, in an order where no rule can expose what an
    /// earlier one hid: secrets first, then whole addresses, then the names inside what is left.
    pub fn text(&mut self, input: &str) -> String {
        if input.is_empty() {
            return String::new();
        }
        // Secrets: the ingest rules again. Counted by the markers they add.
        let before = input.matches("<redacted:").count();
        let mut s = crate::redact::redact(input);
        let added = s.matches("<redacted:").count().saturating_sub(before);
        self.hit("secret", added);

        s = self.replace(&s, url_creds_re(), "url_credentials", |sc, c| {
            format!("{}{}@", &c["scheme"], sc.token("url_credentials", &c["creds"]))
        });
        // `Name <address>` before addresses on their own: the shape names a person outright, whether
        // or not the name is a full one, and the address is handled by the email rule below.
        s = self.replace(&s, name_addr_re(), "person", |sc, c| {
            let norm = norm_name(&c["name"]);
            format!("person-{} <{}>", sc.mac("person", &norm), &c["addr"])
        });
        // Forge links before emails, so the user in `https://alice@github.com/owner/…` cannot hide
        // the host from this rule (the email rule then takes `alice@github.com`); and before the
        // learned-name hunt, so they are counted as what they are.
        s = self.replace(&s, forge_re(), "forge_owner", |sc, c| {
            let (a, b) = forge_owner_span(c);
            let whole = &c[0];
            let raw = &whole[a..b];
            let owner = raw.trim_end_matches('.').to_lowercase();
            if owner.is_empty() || is_forge_page(&c["host"], &owner) {
                return whole.to_string();
            }
            let kept = raw.trim_end_matches('.').len();
            format!("{}owner-{}{}", &whole[..a], sc.mac("owner", &owner), &whole[a + kept..])
        });
        s = self.replace(&s, email_re(), "email", |sc, c| {
            let local = c["local"].to_lowercase();
            if local == "git" || local == "noreply" {
                c[0].to_string() // an SSH remote or a no-reply address names nobody
            } else {
                sc.token("email", &c[0].to_lowercase())
            }
        });
        if let Some(re) = self.owners_re.clone() {
            let mut out = String::with_capacity(s.len());
            let (mut last, mut n) = (0, 0);
            for c in re.captures_iter(&s) {
                let m = c.get(0).expect("group 0 always matches");
                // A handle goes on through letters, digits, `_` and `-`: `@alice-dev` is not `@alice`.
                if s[m.end()..].chars().next().is_some_and(|ch| ch.is_ascii_alphanumeric() || ch == '_' || ch == '-') {
                    continue;
                }
                out.push_str(&s[last..m.start()]);
                out.push_str(&format!("@owner-{}", self.mac("owner", &c["h"].to_lowercase())));
                last = m.end();
                n += 1;
            }
            out.push_str(&s[last..]);
            self.hit("forge_owner", n);
            s = out;
        }
        s = self.replace(&s, home_re(), "home_path", |_, c| {
            // `~/` only where the path went on: a bare `/home/alice` is `~`, not `~/`.
            format!("~{}", c.name("sep").map_or("", |m| m.as_str()))
        });
        if let Some(re) = self.learned_re.clone() {
            let mut n = 0;
            s = re
                .replace_all(&s, |c: &regex::Captures| {
                    n += 1;
                    // The regex folds case by Unicode's simple rules, `to_lowercase` by the full
                    // ones; where they disagree the lookup misses, so fall back to a token for the
                    // match — never to nothing, which would delete it.
                    let norm = norm_name(&c[0]);
                    self.learned.get(&norm).cloned().unwrap_or_else(|| self.token("name", &norm))
                })
                .into_owned();
            self.hit("learned_name", n);
        }
        s = self.replace(&s, ipv4_re(), "ip", |sc, c| {
            let ip = &c[0];
            match ip.parse::<std::net::Ipv4Addr>() {
                Ok(a) if a.is_loopback() || a.is_unspecified() => ip.to_string(),
                Ok(_) => sc.token("ip", ip),
                Err(_) => ip.to_string(), // a version number such as 1.2.300.4
            }
        });
        s = self.replace(&s, ipv6_re(), "ip", |sc, c| {
            let ip = &c[0];
            // At least three groups, so `std::fs` or `a::b` is never mistaken for an address, and it
            // has to parse — `dead::beef` is a valid address but `crate::model` is not.
            let groups = ip.split(':').filter(|g| !g.is_empty()).count();
            match ip.parse::<std::net::Ipv6Addr>() {
                Ok(a) if groups >= 3 && !a.is_loopback() && !a.is_unspecified() => sc.token("ip", ip),
                _ => ip.to_string(),
            }
        });
        s = self.replace(&s, phone_re(), "phone", |sc, c| sc.token("phone", &c[0]));
        s
    }

    /// A path: home directories out, then whatever text rules still apply.
    pub fn path(&mut self, p: &str) -> String {
        self.text(p)
    }

    /// `re.replace_all` with a closure that may leave a match as it was; counts only real changes.
    fn replace(
        &mut self,
        s: &str,
        re: &Regex,
        kind: &str,
        f: impl Fn(&Scrubber, &regex::Captures) -> String,
    ) -> String {
        let mut n = 0;
        let out = re
            .replace_all(s, |c: &regex::Captures| {
                let r = f(self, c);
                if r != c[0] {
                    n += 1;
                }
                r
            })
            .into_owned();
        self.hit(kind, n);
        out
    }
}

/// A name as it is compared: lowercased, its words joined by one space, so "Alice  Smith" and
/// "alice\nsmith" are the same person.
fn norm_name(name: &str) -> String {
    name.split_whitespace().collect::<Vec<_>>().join(" ").to_lowercase()
}

/// The pattern for one learned name: its words with any run of whitespace between them, and a word
/// boundary only at an end that is a word character — `\b` after "Jane Q." would demand a word
/// character next and miss the name before a space.
fn name_pattern(norm: &str) -> String {
    let is_word = |c: Option<char>| c.is_some_and(|c| c.is_alphanumeric() || c == '_');
    let body = norm.split(' ').map(regex::escape).collect::<Vec<_>>().join(r"\s+");
    format!(
        "{}{body}{}",
        if is_word(norm.chars().next()) { r"\b" } else { "" },
        if is_word(norm.chars().last()) { r"\b" } else { "" }
    )
}

macro_rules! lazy_re {
    ($name:ident, $pat:expr) => {
        fn $name() -> &'static Regex {
            static RE: OnceLock<Regex> = OnceLock::new();
            RE.get_or_init(|| Regex::new($pat).expect("static scrub regex"))
        }
    };
}

lazy_re!(email_re, r"(?P<local>[A-Za-z0-9._%+\-]+)@[A-Za-z0-9\-]+(?:\.[A-Za-z0-9\-]+)*\.[A-Za-z]{2,}");
lazy_re!(url_creds_re, r"(?P<scheme>\b[A-Za-z][A-Za-z0-9+.\-]*://)(?P<creds>[^\s/:@]+:[^\s/@]+)@");
// `/home/<u>/`, `/Users/<u>/`, `C:\Users\<u>\` and `C:/Users/<u>/`. The trailing separator is
// optional so a bare `/home/alice` at the end of a string is caught too.
lazy_re!(
    home_re,
    r"(?:/home/|/Users/|[A-Za-z]:[\\/](?:Users|Documents and Settings)[\\/])(?P<u>[A-Za-z0-9._\-]+)(?P<sep>[\\/])?"
);
// `Display Name <local@domain>`, as git trailers and mail headers write a person. Each name word
// starts with a capital, so "thanks to Bob Builder <…>" takes "Bob Builder" and not the words
// before it.
lazy_re!(
    name_addr_re,
    r"(?P<name>\p{Lu}[\p{L}\p{M}'’.\-]*(?: \p{Lu}[\p{L}\p{M}'’.\-]*){0,4}) <(?P<addr>[^<>\s@]+@[^<>\s]+)>"
);
// `github.com/<owner>`, `gitlab.com:<owner>` (an SSH remote) and the like. The owner is a user or
// an organisation; either names who the work belongs to.
// A URL's scheme is captured so a `:port` before the path is told from an SCP remote's colon.
lazy_re!(
    forge_re,
    r"(?i)(?P<scheme>\b[a-z][a-z0-9+.\-]*://(?:[^/@\s]+@)?)?\b(?:[a-z0-9\-]+\.)*(?P<host>github\.com|gitlab\.com|bitbucket\.org|codeberg\.org)(?P<sep>:\d{1,5}/|[/:])(?P<owner>[A-Za-z0-9][A-Za-z0-9_.\-]*)"
);
lazy_re!(ipv4_re, r"\b(?:\d{1,3}\.){3}\d{1,3}\b");
lazy_re!(ipv6_re, r"\b[0-9A-Fa-f]{0,4}(?::[0-9A-Fa-f]{0,4}){2,7}\b");
lazy_re!(phone_re, r"\+\d{1,3}[ \-]?\(?\d{1,4}\)?(?:[ \-]?\d{2,4}){2,4}\b");

#[cfg(test)]
mod tests {
    use super::*;

    fn sc() -> Scrubber {
        Scrubber::new([7u8; 32])
    }

    #[test]
    fn emails_go_but_ssh_remotes_and_noreply_stay() {
        let mut s = sc();
        let out = s.text("mail alice.smith@acme.com; remote git@github.com:o/r; noreply@anthropic.com");
        assert!(!out.contains("alice.smith"), "{out}");
        assert!(out.contains("<pii:email:"), "{out}");
        assert!(out.contains("git@github.com"), "an SSH remote names nobody: {out}");
        assert!(out.contains("noreply@anthropic.com"), "{out}");
        assert_eq!(s.counts()["email"], 1);
    }

    #[test]
    fn the_same_address_is_the_same_token_and_another_key_gives_another() {
        let mut a = sc();
        let x = a.text("alice@acme.com");
        let y = a.text("Alice@ACME.com");
        assert_eq!(x, y, "stable within one share, whatever the case");
        let mut b = Scrubber::new([8u8; 32]);
        assert_ne!(b.text("alice@acme.com"), x, "unlinkable across shares");
    }

    #[test]
    fn a_token_is_not_the_unkeyed_hash_a_dictionary_could_check() {
        // The property that separates this from ingest redaction: hash the guess, compare, learn
        // nothing.
        let out = sc().text("alice@acme.com");
        let unkeyed = blake3::hash(b"alice@acme.com");
        let unkeyed12: String = unkeyed.as_bytes()[..6].iter().map(|b| format!("{b:02x}")).collect();
        assert!(!out.contains(&unkeyed12));
    }

    #[test]
    fn a_pseudonym_is_48_bits_wide() {
        // 32 bits put a collision between two people at ~65k names; two people merged into one
        // pseudonym silently join in the recipient's graph.
        let p = sc().person("Alice Smith");
        assert_eq!(p.len(), "person-".len() + 12, "{p}");
    }

    #[test]
    fn a_learned_name_is_found_however_it_is_spaced_or_punctuated() {
        let mut s = sc();
        s.learn_person("Alice   Smith");
        s.learn_person("Jane Q.");
        s.seal().unwrap();
        let out = s.text("ask Alice\nSmith, or alice  SMITH; Jane Q. agreed");
        assert!(!out.to_lowercase().contains("smith"), "{out}");
        assert!(!out.contains("Jane Q."), "a name ending in punctuation: {out}");
        assert_eq!(s.counts()["learned_name"], 3, "{out}");
        assert!(!out.contains("  ,"), "a match is replaced, never deleted: {out}");
    }

    #[test]
    fn a_bare_home_directory_becomes_a_bare_tilde() {
        let out = sc().text("cwd /home/nicklu");
        assert_eq!(out, "cwd ~");
        let out = sc().text("cwd /home/nicklu/x and C:\\Users\\nicklu\\y");
        assert_eq!(out, "cwd ~/x and ~\\y");
    }

    #[test]
    fn home_directories_become_tilde_and_their_usernames_are_hunted() {
        let mut s = sc();
        s.learn_paths("/home/nicklu/work/acme");
        s.seal().unwrap();
        let out = s.text("ran in /home/nicklu/work/acme as nicklu@laptop, see C:\\Users\\nicklu\\x");
        assert!(!out.to_lowercase().contains("nicklu"), "{out}");
        assert!(out.contains("~/work/acme"), "{out}");
        assert!(out.contains("user-"), "the prompt's username is replaced too: {out}");
    }

    #[test]
    fn generic_usernames_leave_the_path_but_not_the_language() {
        let mut s = sc();
        s.learn_paths("/home/user/project");
        s.seal().unwrap();
        let out = s.text("/home/user/project — the user should never see this");
        assert!(out.starts_with("~/project"), "{out}");
        assert!(out.contains("the user should"), "'user' is a word, not a name: {out}");
    }

    #[test]
    fn full_author_names_leave_prose_but_single_words_do_not() {
        let mut s = sc();
        s.learn_person("Nicholas Lu Chee Seng");
        s.learn_person("Claude");
        s.seal().unwrap();
        let out = s.text("Reviewed by Nicholas Lu Chee Seng using Claude Code.");
        assert!(!out.contains("Nicholas"), "{out}");
        assert!(out.contains("person-"), "{out}");
        assert!(out.contains("Claude Code"), "a single word is not hunted: {out}");
    }

    #[test]
    fn a_person_named_in_a_trailer_is_pseudonymized_and_hunted_in_prose() {
        // Found by the share leak test: a co-author named only in a commit trailer kept their name,
        // because only commit *authors* were learned.
        let msg = "use redb\n\nReviewed-by: Bob Builder <bob.builder@acme.com>\n\
                   Co-Authored-By: Claude <noreply@anthropic.com>";
        let mut s = sc();
        s.learn(msg);
        s.seal().unwrap();
        let out = s.text(&format!("{msg}\nthanks to Bob Builder for the review"));
        assert!(!out.contains("Bob Builder") && !out.contains("bob.builder"), "{out}");
        assert!(out.contains("Reviewed-by: person-"), "the trailer keeps its shape: {out}");
        assert!(out.contains("<noreply@anthropic.com>"), "a no-reply address stays: {out}");
        assert!(out.contains("thanks to person-"), "and the full name is gone from prose: {out}");
    }

    #[test]
    fn url_credentials_are_removed_and_the_url_kept() {
        let mut s = sc();
        let out = s.text("clone https://bob:hunter2@git.acme.com/x.git");
        assert!(!out.contains("hunter2") && !out.contains("bob:"), "{out}");
        assert!(out.contains("https://<pii:url_credentials:") && out.contains("@git.acme.com/x.git"));
    }

    #[test]
    fn addresses_go_but_versions_loopback_and_rust_paths_stay() {
        let mut s = sc();
        let out = s.text(
            "db at 10.0.4.17 and fe80::1ff:fe23:4567:890a; local 127.0.0.1; \
             version 1.2.300.4; use std::fs::read; crate::model::Node",
        );
        assert!(!out.contains("10.0.4.17") && !out.contains("fe80::1ff"), "{out}");
        assert!(out.contains("127.0.0.1") && out.contains("1.2.300.4"), "{out}");
        assert!(out.contains("std::fs::read") && out.contains("crate::model::Node"), "{out}");
        assert_eq!(s.counts()["ip"], 2);
    }

    #[test]
    fn international_phone_numbers_go_but_plain_numbers_stay() {
        let mut s = sc();
        let out = s.text("call +1 415 555 0123 about issue 4155550123 or port 8080");
        assert!(!out.contains("415 555 0123"), "{out}");
        assert!(out.contains("4155550123") && out.contains("8080"), "{out}");
    }

    #[test]
    fn secrets_are_redacted_again_and_counted() {
        let key = format!("sk-{}", "a".repeat(30));
        let mut s = sc();
        let out = s.text(&format!("key {key}"));
        assert!(!out.contains(&key));
        assert_eq!(s.counts()["secret"], 1);
    }

    #[test]
    fn rekeying_keeps_ids_distinct_and_is_keyed() {
        let a = sc();
        assert_ne!(a.rekey(1), a.rekey(2));
        assert_eq!(a.rekey(1), a.rekey(1));
        assert_ne!(a.rekey(1), Scrubber::new([8u8; 32]).rekey(1));
        assert_ne!(a.rekey(1), 1);
    }

    #[test]
    fn a_forge_owner_is_pseudonymized_in_links_and_everywhere_else() {
        let mut s = sc();
        let text = "see https://github.com/Alice-Dev/storage/pull/12, git@github.com:alice-dev/storage.git \
                    and gitlab.com/alice-dev/other; thanks @alice-dev. Docs: github.com/orgs/acme/teams";
        s.learn(text);
        s.seal().unwrap();
        let out = s.text(text);
        assert!(!out.to_lowercase().contains("alice-dev"), "{out}");
        let p = format!("owner-{}", s.mac("owner", "alice-dev"));
        assert!(out.contains(&format!("github.com/{p}/storage/pull/12")), "repo and path kept: {out}");
        assert!(out.contains(&format!("git@github.com:{p}/storage.git")), "{out}");
        assert!(out.contains(&format!("gitlab.com/{p}/other")), "{out}");
        assert!(out.contains(&format!("@{p}")), "the mention goes too: {out}");
        assert!(out.contains("github.com/orgs/"), "a forge page is not an owner: {out}");
        assert_eq!(s.counts()["forge_owner"], 4, "three links and one mention");

        // An owner is often an organisation with an ordinary name: it goes from links and
        // mentions, not from every sentence that uses the word.
        let mut s = sc();
        let text = "uses github.com/google/uuid; we google it and import pkg from github.com/pkg/errors";
        s.learn(text);
        s.seal().unwrap();
        let out = s.text(text);
        assert!(out.contains("we google it") && out.contains("import pkg from"), "{out}");
        assert!(!out.contains("github.com/google/") && !out.contains("github.com/pkg/"), "{out}");
    }

    #[test]
    fn forge_owner_edge_cases_do_not_leak() {
        let mut s = sc();
        let text = "https://github.com:443/alice-dev/repo, ssh://git@ssh.github.com:443/xo, \
                    ssh://git@gitlab.com:22/bob/repo, git@github.com:12345/repo.git, \
                    gitlab.com/orgs/r, github.com/a/repo; @alice-dev@alice-dev, @a and @alice-dev-extra; \
                    https://carol@github.com:443/secret-owner/repo";
        s.learn(text);
        s.seal().unwrap();
        let out = s.text(text);
        let o = |h: &str| format!("owner-{}", s.mac("owner", h));
        // A URL's port is kept and the owner after it goes.
        assert!(out.contains(&format!("https://github.com:443/{}/repo", o("alice-dev"))), "{out}");
        assert!(out.contains(&format!("ssh://git@gitlab.com:22/{}/repo", o("bob"))), "{out}");
        // An SCP remote's owner may be all digits.
        assert!(out.contains(&format!("git@github.com:{}/repo.git", o("12345"))), "{out}");
        // `orgs` is a GitHub page, not a GitLab one; a one-letter owner is still an owner.
        assert!(out.contains(&format!("gitlab.com/{}/r", o("orgs"))), "{out}");
        assert!(out.contains(&format!("github.com/{}/repo", o("a"))), "{out}");
        // Adjacent mentions both go; a longer handle is someone else.
        assert!(out.contains(&format!("@{0}@{0}", o("alice-dev"))), "{out}");
        assert!(out.contains(&format!("@{} and", o("a"))), "{out}");
        assert!(out.contains("@alice-dev-extra"), "{out}");
        assert!(out.contains(&format!("ssh.github.com:443/{}", o("xo"))), "a forge subdomain: {out}");
        assert!(!out.contains("443/alice-dev") && !out.contains(":22/bob"), "{out}");
        // A URL with a user in it: the owner still goes (and the user, as an address).
        assert!(!out.contains("secret-owner") && !out.contains("carol"), "{out}");
        assert!(out.contains(&format!("443/{}/repo", o("secret-owner"))), "{out}");
    }

    #[test]
    fn clean_text_is_left_alone() {
        let clean = "we decided to use redb for the durable store (see src/store.rs, v0.3.0)";
        let mut s = sc();
        assert_eq!(s.text(clean), clean);
        assert!(s.counts().is_empty());
    }
}
