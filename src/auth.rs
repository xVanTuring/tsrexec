use std::collections::HashSet;
use std::fs;
use std::path::Path;

use anyhow::{Context, Result};
use russh::keys::{HashAlg, PublicKey};

#[derive(Debug, Clone, Copy, PartialEq, Eq, clap::ValueEnum)]
pub enum AuthMode {
    /// 需要 SSH 公钥认证（authorized_keys）
    Key,
    /// 信任 tailnet 网络层 ACL，无需 SSH 公钥（可配合 --allow-peer）
    Tailnet,
}

pub fn key_fingerprint(key: &PublicKey) -> String {
    key.fingerprint(HashAlg::Sha256).to_string()
}

pub fn parse_authorized_keys(contents: &str) -> HashSet<String> {
    let mut keys = HashSet::new();

    for (idx, raw) in contents.lines().enumerate() {
        let line = raw.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }

        let tokens: Vec<&str> = line.split_whitespace().collect();
        // authorized_keys 行可能带 options 前缀，从后往前尝试解析出公钥。
        let parsed = (0..tokens.len())
            .find_map(|start| PublicKey::from_openssh(&tokens[start..].join(" ")).ok());

        match parsed {
            Some(key) => {
                keys.insert(key_fingerprint(&key));
            }
            None => {
                tracing::warn!(line = idx + 1, "忽略无法解析的 authorized_keys 行");
            }
        }
    }

    keys
}

pub fn load_authorized_keys(path: &Path) -> Result<HashSet<String>> {
    let contents = fs::read_to_string(path)
        .with_context(|| format!("读取 authorized_keys 失败: {}", path.display()))?;
    let keys = parse_authorized_keys(&contents);
    if keys.is_empty() {
        anyhow::bail!("authorized_keys 中没有可用的公钥: {}", path.display());
    }
    Ok(keys)
}

#[cfg(test)]
mod tests {
    use super::*;
    use russh::keys::Algorithm;

    fn test_key_pair() -> (PublicKey, String) {
        let key = russh::keys::PrivateKey::random(&mut rand::rng(), Algorithm::Ed25519).unwrap();
        let openssh = key.public_key().to_openssh().unwrap();
        (key.public_key().clone(), openssh)
    }

    #[test]
    fn parses_plain_comment_and_option_lines() {
        let (key_a, line_a) = test_key_pair();
        let (key_b, line_b) = test_key_pair();

        let contents = format!(
            "\n# comment\n{line_a} user@host\ncommand=\"/bin/true\" {line_b} other\nnot a key\n"
        );
        let parsed = parse_authorized_keys(&contents);

        assert_eq!(parsed.len(), 2);
        assert!(parsed.contains(&key_fingerprint(&key_a)));
        assert!(parsed.contains(&key_fingerprint(&key_b)));
    }
}
