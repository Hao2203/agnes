use agnes_message::Text;
use serde::Deserialize;

use crate::SkillError;
use crate::skill::MAX_DESCRIPTION_BYTES;

/// The fields a skill recognizes in its frontmatter.
///
/// Unknown fields are ignored so skills can carry provider-specific metadata.
#[derive(Debug, Default, Deserialize)]
struct Frontmatter {
    #[serde(default)]
    name: Option<String>,
    #[serde(default)]
    description: Option<String>,
}

/// The frontmatter and body extracted from a skill file.
pub(crate) struct Parsed {
    /// The trimmed `name`, when the frontmatter declared one.
    pub(crate) name: Option<String>,
    /// The trimmed, non-empty description.
    pub(crate) description: Text,
    /// Everything after the closing `---`, joined with `\n`.
    pub(crate) body: Text,
}

pub(crate) fn parse(raw: &str, location: &Text) -> Result<Parsed, SkillError> {
    let raw = raw.strip_prefix('\u{feff}').unwrap_or(raw);
    let mut lines = raw.lines();
    if lines.next() != Some("---") {
        return Err(SkillError::MissingFrontmatter {
            location: location.clone(),
        });
    }

    let mut yaml = String::new();
    let mut closed = false;
    for line in lines.by_ref() {
        if line == "---" {
            closed = true;
            break;
        }
        if !yaml.is_empty() {
            yaml.push('\n');
        }
        yaml.push_str(line);
    }
    if !closed {
        return Err(SkillError::UnterminatedFrontmatter {
            location: location.clone(),
        });
    }

    let body = lines.collect::<Vec<_>>().join("\n");
    let frontmatter: Frontmatter = if yaml.trim().is_empty() {
        Frontmatter::default()
    } else {
        serde_yaml_ng::from_str(&yaml).map_err(|error| SkillError::MalformedFrontmatter {
            location: location.clone(),
            message: Text::from(error.to_string()),
        })?
    };

    let description = frontmatter
        .description
        .as_deref()
        .map(str::trim)
        .filter(|description| !description.is_empty())
        .ok_or_else(|| SkillError::MissingDescription {
            location: location.clone(),
        })?;
    if description.len() > MAX_DESCRIPTION_BYTES {
        return Err(SkillError::DescriptionTooLong {
            location: location.clone(),
            max: MAX_DESCRIPTION_BYTES,
            len: description.len(),
        });
    }
    if body.trim().is_empty() {
        return Err(SkillError::EmptyBody {
            location: location.clone(),
        });
    }

    Ok(Parsed {
        name: frontmatter.name.map(|name| name.trim().to_owned()),
        description: Text::from(description),
        body: Text::from(body),
    })
}

#[cfg(test)]
mod tests {
    use agnes_message::Text;

    use super::parse;

    fn location() -> Text {
        Text::from("<test>")
    }

    #[test]
    fn parses_name_description_and_body() {
        let parsed = parse(
            "---\nname: demo\ndescription: Does things.\n---\nLine one.\nLine two.\n",
            &location(),
        )
        .unwrap();
        assert_eq!(parsed.name.as_deref(), Some("demo"));
        assert_eq!(parsed.description.as_str(), "Does things.");
        assert_eq!(parsed.body.as_str(), "Line one.\nLine two.");
    }

    #[test]
    fn accepts_a_bom_and_crlf() {
        let parsed = parse(
            "\u{feff}---\r\nname: demo\r\ndescription: Does things.\r\n---\r\nBody.\r\n",
            &location(),
        )
        .unwrap();
        assert_eq!(parsed.name.as_deref(), Some("demo"));
        assert_eq!(parsed.body.as_str(), "Body.");
    }

    #[test]
    fn ignores_unknown_fields() {
        let parsed = parse(
            "---\nname: demo\ndescription: Does things.\nallowed-tools: [Read]\n---\nBody.",
            &location(),
        )
        .unwrap();
        assert_eq!(parsed.description.as_str(), "Does things.");
    }

    #[test]
    fn rejects_missing_and_unterminated_frontmatter() {
        assert!(parse("Body only.", &location()).is_err());
        assert!(parse("---\nname: demo\nBody.", &location()).is_err());
    }

    #[test]
    fn rejects_missing_description_and_empty_body() {
        assert!(parse("---\nname: demo\n---\nBody.", &location()).is_err());
        assert!(
            parse(
                "---\nname: demo\ndescription: Does things.\n---\n\n",
                &location()
            )
            .is_err()
        );
    }

    #[test]
    fn rejects_malformed_yaml() {
        assert!(parse("---\nname: [\n---\nBody.", &location()).is_err());
    }
}
