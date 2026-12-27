use std::{collections::BTreeMap, path::Path};

use serde::{Deserialize, Serialize};

use crate::{ObservedInputs, hash_json, hash_path};

/// Stands for the `OUT_DIR` of a build script in saved search paths.
const OUT_DIR_TOKEN: &str = "${OUT_DIR}";

/// Everything a build script asked for by printing `cargo:` or `cargo::` lines.
///
/// Fields:
/// * cfgs: Values for `--cfg`.
/// * check_cfgs: Values for `--check-cfg`.
/// * env: Environment variables for rustc.
/// * link_libs: Values for `-l`.
/// * link_search: Values for `-L`, dependents need these too.
/// * link_args: Linker arguments and the kind of target they are for, empty for every kind.
/// * metadata: Values for the build scripts of dependents, only used if the package has `links`.
/// * warnings: Messages for the user.
/// * errors: Messages that fail the build.
/// * rerun_files: Files the script depends on.
/// * rerun_env: Environment variables the script depends on.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct ScriptOutput {
    pub cfgs: Vec<String>,
    pub check_cfgs: Vec<String>,
    pub env: BTreeMap<String, String>,
    pub link_libs: Vec<String>,
    pub link_search: Vec<String>,
    pub link_args: Vec<(String, String)>,
    pub metadata: BTreeMap<String, String>,
    pub warnings: Vec<String>,
    pub errors: Vec<String>,
    pub rerun_files: Vec<String>,
    pub rerun_env: Vec<String>
}

impl ScriptOutput {
    /// Parses what a build script printed.  Lines that are not for cargo are ignored.
    ///
    /// # Parameters
    /// * stdout: Everything the script printed.
    /// * out_dir: `OUT_DIR` of the script, replaced by a token in search paths.
    ///
    /// # Errors
    /// * A line is missing its value, or uses an unknown `cargo::` instruction.
    pub fn parse(stdout: &str, out_dir: &Path) -> anyhow::Result<Self> {
        let out_dir = out_dir.display().to_string();
        let mut output = Self::default();

        for line in stdout.lines() {
            // `cargo::` is the newer syntax, only the older one allows unknown keys as metadata
            let (line, is_new) = match (line.strip_prefix("cargo::"), line.strip_prefix("cargo:")) {
                (Some(line), _) => (line, true),
                (None, Some(line)) => (line, false),
                (None, None) => continue
            };
            let Some((key, value)) = line.split_once('=')
                else { anyhow::bail!("Build script printed {line:?} without a value") };
            let value = value.trim_end().to_string();

            match key {
                "rustc-cfg" => output.cfgs.push(value),
                "rustc-check-cfg" => output.check_cfgs.push(value),
                "rustc-env" => insert_pair(&mut output.env, &value)?,
                "rustc-link-lib" => output.link_libs.push(value),
                "rustc-link-search" => output.link_search.push(value.replace(&out_dir, OUT_DIR_TOKEN)),
                "rustc-flags" => output.add_flags(&value, &out_dir)?,
                "rustc-link-arg" => output.link_args.push((String::new(), value)),
                "rustc-link-arg-bins" => output.link_args.push(("bin".to_string(), value)),
                "rustc-link-arg-cdylib" | "rustc-cdylib-link-arg" =>
                    output.link_args.push(("cdylib".to_string(), value)),
                "rustc-link-arg-bin" | "rustc-link-arg-tests"
                    | "rustc-link-arg-examples" | "rustc-link-arg-benches" => {},
                "rerun-if-changed" => output.rerun_files.push(value),
                "rerun-if-env-changed" => output.rerun_env.push(value),
                "warning" => output.warnings.push(value),
                "error" if is_new => output.errors.push(value),
                "metadata" if is_new => insert_pair(&mut output.metadata, &value)?,
                _ if is_new => anyhow::bail!("Unknown build script instruction {key:?}"),
                _ => { output.metadata.insert(key.to_string(), value); }
            }
        }

        Ok(output)
    }

    /// Gets the search paths of this output for the current location of `OUT_DIR`.
    ///
    /// # Parameters
    /// * out_dir: `OUT_DIR` of the script.
    pub fn resolve_link_search(&self, out_dir: &Path) -> Vec<String> {
        self.link_search
            .iter()
            .map(|path| path.replace(OUT_DIR_TOKEN, &out_dir.display().to_string()))
            .collect()
    }

    /// Hashes everything that can affect the compiled package, including the files in `OUT_DIR`.
    ///
    /// The inputs of the script are left out, so a package is not compiled again if its script ran
    /// again but produced the same output.
    ///
    /// # Parameters
    /// * out_dir: `OUT_DIR` of the script.
    ///
    /// # Errors
    /// * A file in `OUT_DIR` cannot be read.
    pub fn digest(&self, out_dir: &Path) -> anyhow::Result<String> {
        let mut effects = self.clone();
        effects.rerun_files.clear();
        effects.rerun_env.clear();
        effects.warnings.clear();
        hash_json(&(effects, hash_path(out_dir, false)?))
    }

    /// Lists the inputs the script asked to be tracked.
    ///
    /// # Parameters
    /// * root: Folder of the package.
    /// * is_local: Whether files of the package can change, published ones cannot.
    ///
    /// # Errors
    /// * An input exists but cannot be read.
    pub fn observed_inputs(&self, root: &Path, is_local: bool) -> anyhow::Result<ObservedInputs> {
        let mut observed = ObservedInputs::default();
        for name in &self.rerun_env { observed.add_env(name); }
        for file in &self.rerun_files {
            if is_local || !root.join(file).starts_with(root) { observed.add_file(root, file)?; }
        }

        // like cargo, assume a script that lists nothing reads the whole package
        let lists_inputs = !self.rerun_env.is_empty() || !self.rerun_files.is_empty();
        if is_local && !lists_inputs { observed.add_file(root, "")?; }

        // scripts can always read the folder they run in
        if is_local { observed.root = Some(root.to_path_buf()); }

        Ok(observed)
    }

    /// Adds the `-l` and `-L` flags of the older `rustc-flags` instruction.
    fn add_flags(&mut self, flags: &str, out_dir: &str) -> anyhow::Result<()> {
        let mut words = flags.split_whitespace();
        while let Some(word) = words.next() {
            let (flag, value) = word.split_at_checked(2).unwrap_or((word, ""));
            let value = if value.is_empty() { words.next().unwrap_or_default() } else { value };
            match flag {
                "-l" => self.link_libs.push(value.to_string()),
                "-L" => self.link_search.push(value.replace(out_dir, OUT_DIR_TOKEN)),
                _ => anyhow::bail!("Only -l and -L are allowed in rustc-flags, found {word:?}")
            }
        }

        Ok(())
    }
}

/// Adds a `KEY=VALUE` pair to a map.
fn insert_pair(map: &mut BTreeMap<String, String>, pair: &str) -> anyhow::Result<()> {
    let Some((key, value)) = pair.split_once('=')
        else { anyhow::bail!("Build script printed {pair:?} instead of KEY=VALUE") };
    map.insert(key.to_string(), value.to_string());
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_both_syntaxes() -> anyhow::Result<()> {
        let stdout = "noise\n\
            cargo:rustc-cfg=a\n\
            cargo::rustc-cfg=b=\"1\"\n\
            cargo:rustc-env=KEY=x=y\n\
            cargo:rustc-flags=-l foo -L/lib\n\
            cargo:rustc-link-search=native=/out/lib\n\
            cargo:include=/include\n\
            cargo::metadata=root=/root\n\
            cargo::error=bad";
        let output = ScriptOutput::parse(stdout, Path::new("/out"))?;

        assert_eq!(output.cfgs, ["a", "b=\"1\""]);
        assert_eq!(output.env.get("KEY").map(String::as_str), Some("x=y"));
        assert_eq!(output.link_libs, ["foo"]);
        assert_eq!(output.link_search, ["/lib", "native=${OUT_DIR}/lib"]);
        assert_eq!(output.resolve_link_search(Path::new("/new")), ["/lib", "native=/new/lib"]);
        assert_eq!(output.metadata.get("include").map(String::as_str), Some("/include"));
        assert_eq!(output.metadata.get("root").map(String::as_str), Some("/root"));
        assert_eq!(output.errors, ["bad"]);
        Ok(())
    }

    #[test]
    fn rejects_invalid_lines() {
        let out_dir = Path::new("/out");
        assert!(ScriptOutput::parse("cargo::unknown=1", out_dir).is_err());
        assert!(ScriptOutput::parse("cargo:rustc-cfg", out_dir).is_err());
        assert!(ScriptOutput::parse("cargo:rustc-env=KEY", out_dir).is_err());
        assert!(ScriptOutput::parse("cargo:rustc-flags=-C x", out_dir).is_err());
    }

    #[test]
    fn digest_ignores_inputs_but_not_effects() -> anyhow::Result<()> {
        let out_dir = Path::new("/ingot-does-not-exist");
        let digest = |stdout| ScriptOutput::parse(stdout, out_dir)?.digest(out_dir);
        let first = digest("cargo:rustc-cfg=a")?;
        assert_eq!(first, digest("cargo:rustc-cfg=a\ncargo:rerun-if-env-changed=X\ncargo:warning=w")?);
        assert_ne!(first, digest("cargo:rustc-cfg=b")?);
        Ok(())
    }

    #[test]
    fn scripts_without_inputs_depend_on_local_packages() -> anyhow::Result<()> {
        let root = Path::new("/ingot-does-not-exist");
        let output = ScriptOutput::parse("", root)?;
        assert!(output.observed_inputs(root, true)?.files.contains_key(""));
        assert!(output.observed_inputs(root, false)?.files.is_empty());
        Ok(())
    }
}
