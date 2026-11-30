//! `wang skill list|show|add|rm`.

use crate::prelude::*;

pub(crate) fn skill_cmd(action: SkillAction) -> Result<()> {
    use wang_daemon::skills::{Skills, parse, skills_dir};
    let sk = Skills::new(skills_dir());
    match action {
        SkillAction::List => {
            let all = sk.list();
            if all.is_empty() {
                println!("No skills yet in {}. wang installs starters when the daemon starts.", sk.dir.display());
            }
            for k in all {
                println!("{:<20} {}", k.name, k.description);
            }
        }
        SkillAction::Show { name } => println!("{}", sk.load(&name)?),
        SkillAction::Rm { name } => {
            if !sk.remove(&name)? {
                bail!("no skill named '{name}'");
            }
            println!("removed {name}");
        }
        SkillAction::Add { path } => {
            let file = if path.is_dir() { path.join("SKILL.md") } else { path.clone() };
            let text = std::fs::read_to_string(&file).with_context(|| format!("reading {}", file.display()))?;
            let (name, description, body) = parse(&text).context("not a skill: SKILL.md needs a --- frontmatter --- with name and description")?;
            println!("{}\n", "─".repeat(60));
            println!("{}", text.trim());
            println!("{}\n", "─".repeat(60));
            println!("A skill is instructions wang follows as if you wrote them. Read it above: only add skills you trust.");
            if sk.get(&name).is_some() {
                println!("(This replaces your existing skill '{name}'.)");
            }
            print!("Add skill '{name}'? [y/N] ");
            use std::io::Write as _;
            std::io::stdout().flush()?;
            let mut a = String::new();
            std::io::stdin().read_line(&mut a)?;
            if !a.trim().to_ascii_lowercase().starts_with('y') {
                println!("not added");
                return Ok(());
            }
            let p = sk.save(&name, &description, &body)?;
            // Helper files next to SKILL.md come along.
            if path.is_dir() {
                for e in std::fs::read_dir(&path)?.flatten() {
                    let n = e.file_name();
                    if n != "SKILL.md" && e.path().is_file() {
                        std::fs::copy(e.path(), p.with_file_name(&n))?;
                    }
                }
            }
            println!("added {} → {}", name, p.display());
        }
    }
    Ok(())
}
