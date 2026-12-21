//! The deck's static web files, embedded in the binary so the gateway serves them to phones with nothing on disk.

macro_rules! embedded {
    ($($name:literal),* $(,)?) => {
        /// Every embedded file, by name.
        pub const FILES: &[(&str, &[u8])] = &[$(($name, include_bytes!(concat!("../../../../wwwroot/", $name)))),*];
    };
}

embedded!(
    "addon-fit.js",
    "addon-unicode11.js",
    "addon-web-links.js",
    "chat.css",
    "chat.js",
    "deck.html",
    "highlight.js",
    "katex.css",
    "katex.js",
    "katex.LICENSE.txt",
    "marked.js",
    "mobile-chat.html",
    "mobile.html",
    "mobile.js",
    "prs.css",
    "prs.js",
    "xterm.css",
    "xterm.js",
);

/// The bytes of an embedded file, matched exactly by name.
pub fn get(name: &str) -> Option<&'static [u8]> {
    FILES.iter().find(|(n, _)| *n == name).map(|(_, bytes)| *bytes)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn all_eighteen_files_are_embedded_and_found_by_exact_name() {
        assert_eq!(FILES.len(), 18);
        for (name, bytes) in FILES {
            assert!(!bytes.is_empty(), "{name}");
            assert_eq!(get(name).map(<[u8]>::len), Some(bytes.len()));
        }
        assert!(get("XTERM.JS").is_none());
        assert!(get("../deck.html").is_none());
        assert!(get("missing.html").is_none());
    }

    #[test]
    fn the_phone_chat_page_names_what_it_loads() {
        let page = String::from_utf8_lossy(get("mobile-chat.html").unwrap());
        for file in ["chat.css", "marked.js", "highlight.js", "chat.js"] {
            assert!(page.contains(&format!("\"{file}\"")), "{file}");
            assert!(get(file).unwrap().len() > 1000, "{file}");
        }
    }
}
