//! Skills that extend an agent with on-demand instructions.
//!
//! A skill is a `SKILL.md` file with YAML frontmatter and a Markdown body.
//! [`Skill`] parses one skill from a directory, a file, or a string, and
//! [`SkillSet`] validates and orders a collection. Neither type knows about
//! tools or providers; `agnes-agent` adapts them for the model.
//!
//! The frontmatter must contain a `description`. `name` is optional and
//! defaults to the directory or file name. Names are lowercase kebab-case.

mod error;
mod frontmatter;
mod skill;
mod skill_name;
mod skill_set;

pub use error::{DiscoveryError, SkillError, SkillSetError};
pub use skill::{MAX_DESCRIPTION_BYTES, MAX_SKILL_BYTES, Skill};
pub use skill_name::{SkillName, SkillNameError};
pub use skill_set::SkillSet;
