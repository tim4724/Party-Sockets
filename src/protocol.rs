use percent_encoding::{AsciiSet, NON_ALPHANUMERIC, utf8_percent_encode};
use url::Url;

// On the wire during rolling deployments. Never remove or reorder retired regions.
const REGIONS: &[&str] = &[
    "ams", "arn", "bom", "cdg", "dfw", "ewr", "fra", "gru", "iad", "jnb", "lax", "lhr", "nrt",
    "ord", "sin", "sjc", "syd", "yyz",
];
const BASE58: &[u8] = b"123456789ABCDEFGHJKLMNPQRSTUVWXYZabcdefghijkmnopqrstuvwxyz";

pub fn region_index(region: &str) -> Option<u64> {
    REGIONS.iter().position(|&r| r == region).map(|i| i as u64)
}

pub fn room_code(region: Option<u64>) -> String {
    let n: u64 = rand::random();
    let mut value = match region {
        Some(id) => (id << 30) | (n & ((1 << 30) - 1)),
        None => n & ((1 << 35) - 1),
    };
    let mut code = [0; 6];
    for digit in code.iter_mut().rev() {
        *digit = BASE58[(value % 58) as usize];
        value /= 58;
    }
    String::from_utf8(code.to_vec()).unwrap()
}

pub fn region_of(code: &str) -> Option<&'static str> {
    if code.len() != 6 {
        return None;
    }
    let mut value = 0u64;
    for digit in code.bytes() {
        value = value * 58 + BASE58.iter().position(|&b| b == digit)? as u64;
    }
    REGIONS.get((value >> 30) as usize).copied()
}

pub fn encode(s: &str) -> String {
    const COMPONENT: &AsciiSet = &NON_ALPHANUMERIC
        .remove(b'-')
        .remove(b'_')
        .remove(b'.')
        .remove(b'!')
        .remove(b'~')
        .remove(b'*')
        .remove(b'\'')
        .remove(b'(')
        .remove(b')');
    utf8_percent_encode(s, COMPONENT).to_string()
}

pub fn controller(template: &str, room: &str, instance: &str) -> Result<String, String> {
    if template.len() > 512 {
        return Err("url too large".into());
    }
    if template.bytes().any(|b| b <= 32 || b == 127) {
        return Err("url must not contain spaces or control characters".into());
    }
    let mut rest = template;
    while let Some((_, tail)) = rest.split_once('{') {
        let Some((name, suffix)) = tail.split_once('}') else {
            break;
        };
        if !matches!(name, "room" | "instance") {
            return Err(format!("Unknown url placeholder: {{{name}}}"));
        }
        rest = suffix;
    }
    // Validate the actual destination. The instance can be empty outside Fly.
    let resolved = template
        .replace("{room}", room)
        .replace("{instance}", &encode(instance));
    if resolved.contains(['{', '}']) {
        return Err("url has an unmatched placeholder brace".into());
    }
    let url = Url::parse(&resolved).map_err(|_| "url is not a valid URL")?;
    if url.scheme() != "https" {
        return Err("url must be an https URL".into());
    }
    // The URL parser repairs missing or extra slashes. Native launchers need
    // an explicit host in the original spelling we return to them.
    if resolved
        .split_once(':')
        .and_then(|(_, rest)| rest.strip_prefix("//"))
        .is_none_or(|rest| rest.starts_with(['/', '\\']))
    {
        return Err("url is not a valid URL".into());
    }
    Ok(resolved)
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn regional_codes() {
        for (i, &region) in REGIONS.iter().enumerate() {
            assert_eq!(region_of(&room_code(Some(i as u64))), Some(region));
        }
        for invalid in ["", "11111", "1111111", "zzzzzz", "O11111", "000000"] {
            assert_eq!(region_of(invalid), None);
        }
        assert_eq!(region_of("E64fHZ"), Some("iad"));
    }
    #[test]
    fn controller_requires_an_explicit_https_authority() {
        for invalid in [
            "https:controller.example/play",
            "https:/controller.example/play",
            r"https:\controller.example/play",
            r"https:/\controller.example/play",
            r"https:\\controller.example/play",
            "https:///controller.example/play",
            r"https://\controller.example/play",
        ] {
            assert!(controller(invalid, "ABCDEF", "").is_err(), "{invalid}");
        }
        assert_eq!(
            controller("HTTPS://controller.example/{room}", "ABCDEF", "").unwrap(),
            "HTTPS://controller.example/ABCDEF"
        );
    }

    #[test]
    fn url_encoding() {
        assert_eq!(
            controller("https://x/{instance}/{room}", "ABCDEF", "a ?/").unwrap(),
            "https://x/a%20%3F%2F/ABCDEF"
        );
        assert!(controller("https://x/}", "", "").is_err());
        assert!(controller("https://{instance}", "ABCDEF", "").is_err());
        assert!(controller("https://{instance}/play/{room}", "ABCDEF", "").is_err());
        assert_eq!(
            controller("https://x/{room}#{instance}", "ABCDEF", "").unwrap(),
            "https://x/ABCDEF#"
        );
    }
}
