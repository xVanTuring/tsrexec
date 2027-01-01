use std::fmt;
use std::net::IpAddr;

#[derive(Debug, Clone)]
pub struct PeerInfo {
    pub hostname: String,
    pub fqdn: String,
    pub tags: Vec<String>,
    pub ip: IpAddr,
}

impl PeerInfo {
    /// 匹配 hostname / FQDN / IP，或 `tag:<name>`（支持 `*` 与 `?` 通配，大小写不敏感）。
    pub fn matches(&self, pattern: &str) -> bool {
        let pattern = pattern.trim();
        if pattern.is_empty() {
            return false;
        }

        if let Some(rest) = pattern.strip_prefix("tag:") {
            return self.tags.iter().any(|tag| {
                let bare = tag.strip_prefix("tag:").unwrap_or(tag);
                wildcard_match(rest, bare)
            });
        }

        wildcard_match(pattern, &self.hostname)
            || wildcard_match(pattern, &self.fqdn)
            || wildcard_match(pattern, &self.ip.to_string())
    }
}

impl fmt::Display for PeerInfo {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{} ({})", self.fqdn, self.ip)?;
        if !self.tags.is_empty() {
            write!(f, " [{}]", self.tags.join(", "))?;
        }
        Ok(())
    }
}

pub fn wildcard_match(pattern: &str, text: &str) -> bool {
    let p: Vec<char> = pattern.to_lowercase().chars().collect();
    let t: Vec<char> = text.to_lowercase().chars().collect();

    let (mut pi, mut ti) = (0usize, 0usize);
    let mut star: Option<usize> = None;
    let mut star_text = 0usize;

    while ti < t.len() {
        if pi < p.len() && (p[pi] == '?' || p[pi] == t[ti]) {
            pi += 1;
            ti += 1;
        } else if pi < p.len() && p[pi] == '*' {
            star = Some(pi);
            pi += 1;
            star_text = ti;
        } else if let Some(s) = star {
            pi = s + 1;
            star_text += 1;
            ti = star_text;
        } else {
            return false;
        }
    }

    while pi < p.len() && p[pi] == '*' {
        pi += 1;
    }

    pi == p.len()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn wildcard_matching() {
        assert!(wildcard_match("laptop", "laptop"));
        assert!(wildcard_match("lap*", "laptop"));
        assert!(wildcard_match("*top", "laptop"));
        assert!(wildcard_match("l?ptop", "laptop"));
        assert!(wildcard_match("*", "anything"));
        assert!(wildcard_match("LAPTOP", "laptop"));
        assert!(!wildcard_match("laptop", "laptop2"));
        assert!(!wildcard_match("desktop", "laptop"));
        assert!(wildcard_match("a*b*c", "axxbyyc"));
        assert!(!wildcard_match("a*b*c", "axxbyy"));
    }

    #[test]
    fn peer_matches_patterns() {
        let peer = PeerInfo {
            hostname: "laptop".into(),
            fqdn: "laptop.tail123.ts.net".into(),
            tags: vec!["tag:dev".into(), "tag:laptop".into()],
            ip: "100.64.0.2".parse().unwrap(),
        };

        assert!(peer.matches("laptop"));
        assert!(peer.matches("*.ts.net"));
        assert!(peer.matches("100.64.0.2"));
        assert!(peer.matches("tag:dev"));
        assert!(peer.matches("tag:la*"));
        assert!(!peer.matches("tag:prod"));
        assert!(!peer.matches("desktop"));
    }
}
