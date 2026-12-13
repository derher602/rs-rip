//! Lists of links in a text file, for downloading many things at once.

use std::fs;
use std::path::Path;

use crate::link::{self, Link};

/// The links in a file, and the lines that weren't links. A line may hold several links, and
/// anything after a "#" is a comment.
pub fn read(path: &Path, storefront: &str) -> Result<(Vec<Link>, Vec<String>), String> {
    let text = fs::read_to_string(path).map_err(|e| format!("Cannot read {}: {e}", path.display()))?;
    Ok(parse(&text, storefront))
}

fn parse(text: &str, storefront: &str) -> (Vec<Link>, Vec<String>) {
    let mut links: Vec<Link> = Vec::new();
    let mut skipped = Vec::new();
    for (number, line) in text.lines().enumerate() {
        let line = line.split(" #").next().unwrap_or_default();
        if line.trim_start().starts_with('#') {
            continue;
        }
        for word in line.split_whitespace() {
            match link::parse(word, storefront) {
                Ok(link) if links.iter().any(|l| l.url == link.url) => {}
                Ok(link) => links.push(link),
                Err(e) => skipped.push(format!("line {}: {word} ({e})", number + 1)),
            }
        }
    }
    (links, skipped)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn links_comments_and_mistakes() {
        let text = "# my list\n\
                    https://music.apple.com/us/album/1100001 https://music.apple.com/jp/album/2200002\n\
                    \n   \n\
                    https://music.apple.com/us/album/3300003?i=4400004   # a song\n\
                    not a link\n\
                    https://music.apple.com/us/album/1100001\n";
        let (links, skipped) = parse(text, "us");
        let urls: Vec<&str> = links.iter().map(|l| l.url.as_str()).collect();
        assert_eq!(urls.len(), 3, "{urls:?}");
        assert!(urls[1].contains("/jp/"));
        assert!(urls[2].ends_with("?i=4400004"));
        assert_eq!(skipped.len(), 3, "{skipped:?}");
        assert!(skipped[0].starts_with("line 6: not"));
    }

    #[test]
    fn missing_file() {
        assert!(read(Path::new("/nonexistent/list.txt"), "us").unwrap_err().starts_with("Cannot read"));
    }
}
