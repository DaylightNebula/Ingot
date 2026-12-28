//! Builds small projects with the finished program.  Every test has its own shared folder and its own home of
//! cargo, so the ones of the user are never used.

use std::{
    env, fs, io::{Read, Write}, net::TcpListener, path::{Path, PathBuf}, process::{Child, Command, Output, Stdio}, thread, time::{Duration, Instant}
};

use anyhow::Context;

/// A build script that prints the variables cargo sets for the profile.
const PRINT_PROFILE: &str = r#"fn main() {
    let get = |name: &str| std::env::var(name).unwrap_or_default();
    println!("cargo:rustc-env=SCRIPT={} {} {}", get("PROFILE"), get("OPT_LEVEL"), get("DEBUG"));
}"#;

/// A folder with everything a test needs, deleted once the test is done.
///
/// Fields:
/// * root: Folder of the test, projects are in here.
struct Sandbox {
    root: PathBuf
}

impl Sandbox {
    /// Creates an empty folder, `name` has to be unique.
    fn new(name: &str) -> anyhow::Result<Self> {
        let root = env::temp_dir().join(format!("ingot-e2e-{name}-{}", std::process::id()));
        if root.exists() { fs::remove_dir_all(&root)?; }
        fs::create_dir_all(&root)?;
        Ok(Self { root: fs::canonicalize(root)? })
    }

    /// Writes files, each one is a path and its content.
    fn write(&self, files: &[(&str, &str)]) -> anyhow::Result<()> {
        for (path, content) in files {
            let path = self.root.join(path);
            fs::create_dir_all(path.parent().context("File has no folder")?)?;
            fs::write(path, content)?;
        }
        Ok(())
    }

    /// Creates the command for ingot in a folder, without any settings of the user.
    fn command(&self, folder: &str, args: &[&str]) -> Command {
        let mut command = Command::new(env!("CARGO_BIN_EXE_ingot"));
        command
            .current_dir(self.root.join(folder))
            .args(args)
            .env("INGOT_HOME", self.root.join("ingot-home"))
            .env("CARGO_HOME", self.root.join("cargo-home"));
        for name in ["RUSTFLAGS", "CARGO_ENCODED_RUSTFLAGS", "CARGO_BUILD_RUSTFLAGS", "CARGO_INCREMENTAL", "CARGO_BUILD_JOBS"] {
            command.env_remove(name);
        }
        command
    }

    /// Runs ingot, fails if it does.
    fn ingot(&self, folder: &str, args: &[&str]) -> anyhow::Result<Output> { check(&mut self.command(folder, args)) }

    /// Runs ingot and returns what it and the programs it starts print to stdout.
    fn stdout(&self, folder: &str, args: &[&str]) -> anyhow::Result<String> {
        Ok(text(&self.ingot(folder, args)?.stdout))
    }

    /// Creates a git repository from a folder, packages in it are shared between projects.
    fn commit(&self, folder: &str) -> anyhow::Result<()> {
        for args in [
            vec!["init", "--quiet", "--initial-branch=main"],
            vec!["add", "."],
            vec!["-c", "user.name=test", "-c", "user.email=test@example.com", "commit", "--quiet", "--message=test"]
        ] {
            check(Command::new("git").current_dir(self.root.join(folder)).args(args))?;
        }
        Ok(())
    }
}

impl Drop for Sandbox {
    /// Deletes the folder, unless the test failed.
    fn drop(&mut self) { if !std::thread::panicking() { let _ = fs::remove_dir_all(&self.root); } }
}

/// Runs a command and fails with its messages if it does.
fn check(command: &mut Command) -> anyhow::Result<Output> {
    let output = command.output().with_context(|| format!("Failed to start {command:?}"))?;
    anyhow::ensure!(output.status.success(), "{command:?} failed:\n{}{}", text(&output.stdout), text(&output.stderr));
    Ok(output)
}

/// Runs a command that has to fail, returns its messages.
fn fails(command: &mut Command) -> anyhow::Result<String> {
    let output = command.output().with_context(|| format!("Failed to start {command:?}"))?;
    anyhow::ensure!(!output.status.success(), "{command:?} did not fail:\n{}", text(&output.stderr));
    Ok(text(&output.stderr))
}

/// Converts the output of a program.
fn text(bytes: &[u8]) -> String { String::from_utf8_lossy(bytes).trim().to_string() }

/// Creates the manifest of a package.
fn manifest(name: &str, rest: &str) -> String {
    format!("[package]\nname = {name:?}\nversion = \"0.1.0\"\nedition = \"2021\"\n{rest}")
}

/// Lists the crates that were compiled, from messages like `Compiling [1/2] name`.
fn compiled(output: &Output) -> Vec<String> {
    let mut names = text(&output.stderr)
        .lines()
        .filter_map(|line| Some(line.strip_prefix("Compiling [")?.split_once("] ")?.1.to_string()))
        .collect::<Vec<_>>();
    names.sort();
    names
}

/// Lists every file below a folder.
fn files(folder: &Path) -> anyhow::Result<Vec<PathBuf>> {
    let mut found = Vec::new();
    if !folder.exists() { return Ok(found) }
    for entry in fs::read_dir(folder)? {
        let path = entry?.path();
        if path.is_dir() { found.extend(files(&path)?); } else { found.push(path); }
    }
    Ok(found)
}

#[test]
fn profiles_choose_the_settings_and_the_folder() -> anyhow::Result<()> {
    let sandbox = Sandbox::new("profiles")?;
    let main = r#"fn main() { println!("{} {}", cfg!(debug_assertions), env!("SCRIPT")); }"#;
    let profiles = "[profile.fast]\ninherits = \"release\"\nopt-level = \"s\"\ndebug = \"line-tables-only\"";
    sandbox.write(&[
        ("app/Cargo.toml", &manifest("app", profiles)),
        ("app/build.rs", PRINT_PROFILE),
        ("app/src/main.rs", main),
        ("app/tests/t.rs", r#"#[test] fn shows() { println!("test {}", cfg!(debug_assertions)); }"#)
    ])?;

    for (args, folder, expected) in [
        (vec!["run"], "debug", "true debug 0 true"),
        (vec!["run", "--release"], "release", "false release 3 false"),
        (vec!["run", "--profile", "fast"], "fast", "false release s true")
    ] {
        assert_eq!(sandbox.stdout("app", &args)?, expected);
        let output = check(&mut Command::new(sandbox.root.join("app/target").join(folder).join("app")))?;
        assert_eq!(text(&output.stdout), expected);
    }

    // tests use their own profile, and every result is still there afterwards
    assert!(sandbox.stdout("app", &["test", "--", "--nocapture"])?.contains("test true"));
    assert!(sandbox.stdout("app", &["test", "--release", "--", "--nocapture"])?.contains("test false"));
    for args in [vec!["build"], vec!["build", "--release"]] {
        assert!(compiled(&sandbox.ingot("app", &args)?).is_empty(), "{args:?}");
    }

    let error = fails(&mut sandbox.command("app", &["build", "--profile", "missing"]))?;
    assert!(error.contains("\"missing\" is not defined"), "{error}");
    fails(&mut sandbox.command("app", &["build", "--release", "--profile", "fast"]))?;
    Ok(())
}

#[test]
fn aborting_programs_can_use_macros_and_tests() -> anyhow::Result<()> {
    let sandbox = Sandbox::new("panic")?;
    let dependencies = "[dependencies]\nshared = { path = \"../shared\" }\n";
    let release = "[build-dependencies]\nshared = { path = \"../shared\" }\nmacros = { path = \"../macros\" }\n\
        [profile.release]\npanic = \"abort\"\nlto = true\ncodegen-units = 1\n";
    sandbox.write(&[
        ("shared/Cargo.toml", &manifest("shared", "")),
        ("shared/src/lib.rs", "pub fn value() -> u8 { 7 }\npub const ABORTS: bool = cfg!(panic = \"abort\");"),
        ("macros/Cargo.toml", &manifest("macros", &format!("{dependencies}[lib]\nproc-macro = true"))),
        (
            "macros/src/lib.rs",
            "#[proc_macro] pub fn value(_: proc_macro::TokenStream) -> proc_macro::TokenStream {\n\
                shared::value().to_string().parse().unwrap()\n}"
        ),
        ("app/Cargo.toml", &manifest("app", &format!("{dependencies}macros = {{ path = \"../macros\" }}\n{release}"))),
        ("app/build.rs", "fn main() { assert!(!shared::ABORTS && macros::value!() == 7); }"),
        (
            "app/src/main.rs",
            "fn main() { println!(\"{} {}\", macros::value!() + shared::value(), shared::ABORTS); }\n\
            #[test] #[should_panic] fn unwinds() { assert!(shared::ABORTS); }"
        )
    ])?;

    // the library is compiled once for the build script and the macro, and once for the program
    let output = sandbox.ingot("app", &["run", "--release"])?;
    assert_eq!(text(&output.stdout), "14 true");
    assert_eq!(compiled(&output), ["app", "app (build script)", "macros", "shared", "shared"]);
    assert!(sandbox.stdout("app", &["test", "--release"])?.contains("1 passed"));

    // without optimizations both can use the same file
    assert_eq!(compiled(&sandbox.ingot("app", &["build"])?), ["app", "app (build script)", "macros", "shared"]);
    Ok(())
}

#[test]
fn only_the_workspace_has_profiles() -> anyhow::Result<()> {
    let sandbox = Sandbox::new("workspace")?;
    let main = r#"fn main() { println!("{} {}", env!("SCRIPT"), dep::CHECKED); }"#;
    let member = "[dependencies]\ndep = { path = \"../../dep\" }\n[profile.dev]\nopt-level = 3\n";
    sandbox.write(&[
        (
            "ws/Cargo.toml",
            "[workspace]\nmembers = [\"app\"]\n[profile.dev]\nopt-level = 1\n[profile.dev.package.\"*\"]\ndebug-assertions = false\n\
            [profile.dev.package.unknown]\nopt-level = 2"
        ),
        ("ws/app/Cargo.toml", &manifest("app", member)),
        ("ws/app/build.rs", PRINT_PROFILE),
        ("ws/app/src/main.rs", main),
        ("dep/Cargo.toml", &manifest("dep", "")),
        ("dep/src/lib.rs", "pub const CHECKED: bool = cfg!(debug_assertions);")
    ])?;

    let output = sandbox.ingot("ws/app", &["run"])?;
    assert_eq!(text(&output.stdout), "debug 1 true false");
    let messages = text(&output.stderr);
    assert!(messages.contains("ws/app\" are ignored") && messages.contains("\"unknown\""), "{messages}");
    Ok(())
}

#[test]
fn flags_and_variables_of_cargos_config_are_used() -> anyhow::Result<()> {
    let sandbox = Sandbox::new("config")?;
    let main = r#"fn main() {
        println!("{} {} {:?} {}", cfg!(from_config), env!("SCRIPT"), option_env!("IN_CODE"), std::env::var("DATA").unwrap());
    }"#;
    let script = r#"fn main() {
        let flags = std::env::var("CARGO_ENCODED_RUSTFLAGS").unwrap().replace('\u{1f}', "|");
        println!("cargo::rustc-check-cfg=cfg(from_config)\ncargo:rustc-env=SCRIPT={flags}");
    }"#;
    let config = "[build]\nrustflags = [\"--cfg\", \"from_config\"]\n[env]\nIN_CODE = \"config\"\n\
        DATA = { value = \"data\", relative = true, force = true }";
    sandbox.write(&[
        ("app/Cargo.toml", &manifest("app", "")),
        ("app/build.rs", script),
        ("app/src/main.rs", main),
        ("app/.cargo/config.toml", config)
    ])?;
    let data = sandbox.root.join("app/data").display().to_string();
    let run = |variables: &[(&str, &str)]| -> anyhow::Result<String> {
        let output = check(sandbox.command("app", &["run"]).envs(variables.iter().copied()))?;
        Ok(text(&output.stdout))
    };

    let from_config = format!("true --cfg|from_config Some(\"config\") {data}");
    assert_eq!(run(&[("DATA", "replaced")])?, from_config);
    assert_eq!(run(&[("IN_CODE", "mine")])?, format!("true --cfg|from_config Some(\"mine\") {data}"));

    // the environment replaces the flags, and going back finds the first program again
    assert_eq!(run(&[("RUSTFLAGS", "-Copt-level=1")])?, format!("false -Copt-level=1 Some(\"config\") {data}"));
    assert_eq!(run(&[("RUSTFLAGS", "")])?, format!("false  Some(\"config\") {data}"));
    assert_eq!(run(&[])?, from_config);
    let error = fails(sandbox.command("app", &["build"]).env("RUSTFLAGS", "--not-a-flag"))?;
    assert!(error.contains("Failed to use the rustflags"), "{error}");
    Ok(())
}

#[test]
#[cfg(unix)]
fn a_configured_linker_is_used() -> anyhow::Result<()> {
    use std::os::unix::fs::PermissionsExt;

    let sandbox = Sandbox::new("linker")?;
    sandbox.write(&[
        ("app/Cargo.toml", &manifest("app", "")),
        ("app/src/main.rs", "fn main() {}"),
        ("app/tools/my-cc", "#!/bin/sh\ntouch \"$MARKER\"\nexec cc \"$@\"\n"),
        ("app/.cargo/config.toml", "[target.'cfg(unix)']\nlinker = \"tools/my-cc\"")
    ])?;
    fs::set_permissions(sandbox.root.join("app/tools/my-cc"), fs::Permissions::from_mode(0o755))?;
    let marker = sandbox.root.join("marker");
    check(sandbox.command("app", &["build"]).env("MARKER", &marker))?;
    assert!(marker.exists());
    Ok(())
}

#[test]
fn flags_are_part_of_shared_results_and_secrets_are_not() -> anyhow::Result<()> {
    let sandbox = Sandbox::new("shared-flags")?;
    let git = format!("[dependencies]\ndep = {{ git = {:?} }}", format!("file://{}", sandbox.root.join("dep").display()));
    sandbox.write(&[
        ("dep/Cargo.toml", &manifest("dep", "")),
        ("dep/src/lib.rs", "#![allow(unexpected_cfgs)] pub const X: bool = cfg!(x);"),
        ("first/Cargo.toml", &manifest("app", &git)),
        ("first/src/main.rs", "fn main() { println!(\"{}\", dep::X); }"),
        ("second/Cargo.toml", &manifest("app", &git)),
        ("second/src/main.rs", "fn main() { println!(\"{}\", dep::X); }")
    ])?;
    sandbox.commit("dep")?;

    // the same flags find the same file in another project, others do not
    assert_eq!(sandbox.stdout("first", &["run"])?, "false");
    let with_flag = check(sandbox.command("first", &["run"]).env("RUSTFLAGS", "--cfg x"))?;
    assert_eq!((text(&with_flag.stdout).as_str(), compiled(&with_flag).len()), ("true", 2));
    let second = check(sandbox.command("second", &["run"]).env("RUSTFLAGS", "--cfg x"))?;
    assert_eq!((text(&second.stdout).as_str(), compiled(&second)), ("true", vec!["app".to_string()]));

    // nothing with a secret is saved in the shared folder
    let shared = sandbox.root.join("ingot-home/builds");
    let before = files(&shared.join("v1/units"))?;
    assert!(before.iter().any(|file| file.ends_with("libdep.rlib")));
    let flags = "--cfg key=\"hunter2\"";
    let secret = check(sandbox.command("second", &["run"]).env("RUSTFLAGS", flags).env("MY_TOKEN", "hunter2"))?;
    assert_eq!(compiled(&secret), ["app", "dep"]);
    assert_eq!(files(&shared.join("v1/units"))?, before);
    Ok(())
}

#[test]
#[cfg(unix)]
fn libraries_for_other_languages_are_in_the_output_folder() -> anyhow::Result<()> {
    let sandbox = Sandbox::new("crate-types")?;
    let (suffix, name) = if cfg!(target_os = "macos") { ("dylib", "install_name") } else { ("so", "soname") };
    let script = format!("fn main() {{ println!(\"cargo:rustc-link-arg-cdylib=-Wl,-{name},@rpath/renamed.{suffix}\"); }}");
    sandbox.write(&[
        (
            "app/Cargo.toml",
            &manifest("my-app", "[lib]\ncrate-type = [\"cdylib\", \"staticlib\", \"lib\"]\n[profile.release]\nlto = true")
        ),
        ("app/build.rs", &script),
        ("app/src/lib.rs", "#[no_mangle] pub extern \"C\" fn answer() -> i32 { 42 }"),
        ("app/src/main.rs", "fn main() { println!(\"{}\", my_app::answer()); }"),
        ("main.c", "#include <stdio.h>\nint answer(void);\nint main(void) { printf(\"%d\\n\", answer()); return 0; }")
    ])?;
    assert_eq!(sandbox.stdout("app", &["run"])?, "42");
    assert!(!sandbox.root.join("app/target/debug/libmy_app.a").exists());

    for (args, folder) in [(vec!["build"], "debug"), (vec!["build", "--release"], "release")] {
        let output = sandbox.ingot("app", &args)?;
        assert!(output.stdout.is_empty());
        let folder = sandbox.root.join("app/target").join(folder);
        let [shared, fixed, rust] = [suffix, "a", "rlib"].map(|end| folder.join(format!("libmy_app.{end}")));
        assert!(rust.is_file() && folder.join("my-app").is_file());
        let content = fs::read(&shared)?;
        assert!(content.windows(7).any(|part| part == b"renamed"));

        // both can be used from C
        fs::copy(&shared, folder.join(format!("renamed.{suffix}")))?;
        for (library, path) in [(&fixed, "static"), (&shared, "shared")] {
            let program = sandbox.root.join(path);
            let mut command = Command::new("cc");
            command.arg(sandbox.root.join("main.c")).arg(library).arg("-o").arg(&program);
            if cfg!(target_os = "linux") { command.args(["-lpthread", "-ldl", "-lm"]); }
            check(command.arg(format!("-Wl,-rpath,{}", folder.display())))?;
            assert_eq!(text(&check(&mut Command::new(&program))?.stdout), "42", "{library:?}");
        }
    }

    // deleted files come back without compiling anything
    fs::remove_file(sandbox.root.join("app/target/debug/libmy_app.a"))?;
    assert!(compiled(&sandbox.ingot("app", &["build", "--lib"])?).is_empty());
    assert!(sandbox.root.join("app/target/debug/libmy_app.a").is_file());
    assert!(sandbox.stdout("app", &["test"])?.contains("0 failed"));
    Ok(())
}

#[test]
fn dynamic_libraries_of_dependencies_are_found() -> anyhow::Result<()> {
    let sandbox = Sandbox::new("dylib")?;
    sandbox.write(&[
        ("app/Cargo.toml", &manifest("app", "[dependencies]\nplug = { path = \"../plug\" }\nonly-c = { path = \"../only-c\" }")),
        ("app/src/main.rs", "fn main() { println!(\"{}\", plug::value()); }\n#[test] fn works() { assert_eq!(plug::value(), 5); }"),
        ("plug/Cargo.toml", &manifest("plug", "[lib]\ncrate-type = [\"dylib\"]")),
        ("plug/src/lib.rs", "pub fn value() -> u8 { 5 }"),
        ("only-c/Cargo.toml", &manifest("only-c", "[lib]\ncrate-type = [\"cdylib\"]")),
        ("only-c/src/lib.rs", "")
    ])?;
    let output = sandbox.ingot("app", &["run"])?;
    assert_eq!(text(&output.stdout), "5");
    assert!(text(&output.stderr).contains("cannot use the library of \"only-c\""));
    assert!(sandbox.stdout("app", &["test"])?.contains("1 passed"));
    Ok(())
}

#[test]
fn only_local_packages_compile_incrementally() -> anyhow::Result<()> {
    let sandbox = Sandbox::new("inc")?;
    let url = format!("file://{}", sandbox.root.join("dep").display());
    let dependencies = format!("[dependencies]\nlocal = {{ path = \"../local\" }}\ndep = {{ git = {url:?} }}\n");
    let profile = "[profile.release-inc]\ninherits = \"release\"\nincremental = true\n[profile.dev-full]\ninherits = \"dev\"\nincremental = false";
    sandbox.write(&[
        ("dep/Cargo.toml", &manifest("dep", "")),
        ("dep/src/lib.rs", "pub const N: u8 = 1;"),
        ("local/Cargo.toml", &manifest("local", "")),
        ("local/src/lib.rs", "pub fn n() -> u8 { dep() }\nfn dep() -> u8 { 1 }"),
        ("app/Cargo.toml", &manifest("app", &format!("{dependencies}{profile}"))),
        ("app/src/main.rs", "fn main() { println!(\"{}\", local::n() + dep::N); }")
    ])?;
    sandbox.commit("dep")?;
    let folder = sandbox.root.join("app/target/ingot/v1/incremental");
    let crates = || -> anyhow::Result<Vec<String>> {
        if !folder.exists() { return Ok(Vec::new()) }
        let mut names = fs::read_dir(&folder)?
            .map(|entry| Ok(entry?.file_name().to_string_lossy().into_owned()))
            .collect::<anyhow::Result<Vec<_>>>()?;
        names.sort();
        Ok(names)
    };

    // release builds, `CARGO_INCREMENTAL` and profiles can turn it off
    assert_eq!(sandbox.stdout("app", &["run", "--release"])?, "2");
    assert_eq!(sandbox.stdout("app", &["run", "--profile", "dev-full"])?, "2");
    check(sandbox.command("app", &["run"]).env("CARGO_INCREMENTAL", "0"))?;
    assert!(crates()?.is_empty());

    // the data of a crate is still used after it or a dependency changed
    assert_eq!(sandbox.stdout("app", &["run"])?, "2");
    let before = crates()?;
    assert_eq!(before.iter().map(|name| name.split('-').next().unwrap_or_default()).collect::<Vec<_>>(), ["app", "local"]);
    sandbox.write(&[("local/src/lib.rs", "pub fn n() -> u8 { dep() }\nfn dep() -> u8 { 4 }")])?;
    let output = sandbox.ingot("app", &["run"])?;
    assert_eq!((text(&output.stdout).as_str(), compiled(&output)), ("5", vec!["app".to_string(), "local".to_string()]));
    assert_eq!(crates()?, before);

    // checking has its own data, and nothing of this is shared
    sandbox.ingot("app", &["check"])?;
    assert_eq!(crates()?.len(), 3);
    sandbox.ingot("app", &["build", "--profile", "release-inc"])?;
    assert_eq!(crates()?.len(), 5);
    assert!(files(&sandbox.root.join("ingot-home"))?.iter().all(|file| !file.to_string_lossy().contains("incremental")));
    Ok(())
}

/// Creates a project that uses local packages, each one is a name and the code of its library.
fn write_packages(sandbox: &Sandbox, packages: &[(&str, &str)]) -> anyhow::Result<()> {
    let mut dependencies = "[dependencies]\n".to_string();
    for (name, code) in packages {
        dependencies += &format!("{name} = {{ path = \"../{name}\" }}\n");
        sandbox.write(&[(&format!("{name}/Cargo.toml"), &manifest(name, "")), (&format!("{name}/src/lib.rs"), code)])?;
    }
    sandbox.write(&[("app/Cargo.toml", &manifest("app", &dependencies)), ("app/src/main.rs", "fn main() {}")])
}

/// Waits until a program is done, and stops it if that takes far too long.
fn finish(mut child: Child) -> anyhow::Result<Output> {
    let start = Instant::now();
    while child.try_wait()?.is_none() {
        if start.elapsed() > Duration::from_secs(60) {
            child.kill()?;
            anyhow::bail!("The program never ends");
        }
        thread::sleep(Duration::from_millis(20));
    }
    Ok(child.wait_with_output()?)
}

#[test]
fn independent_packages_build_at_the_same_time() -> anyhow::Result<()> {
    let sandbox = Sandbox::new("parallel")?;

    // each script only ends after the other one started
    let script = r#"fn main() {
        let folder = std::path::PathBuf::from(std::env::var("MEETING").unwrap());
        let name = std::env::var("CARGO_PKG_NAME").unwrap();
        std::fs::write(folder.join(&name), "").unwrap();
        let other = folder.join(if name == "one" { "two" } else { "one" });
        for _ in 0..500 {
            if other.exists() {
                println!("cargo:rustc-env=JOBS={}", std::env::var("NUM_JOBS").unwrap());
                return
            }
            std::thread::sleep(std::time::Duration::from_millis(20));
        }
        panic!("the other script never started");
    }"#;
    let code = "pub const JOBS: &str = env!(\"JOBS\");";
    write_packages(&sandbox, &[("one", code), ("two", code)])?;
    sandbox.write(&[
        ("one/build.rs", script),
        ("two/build.rs", script),
        ("app/src/main.rs", "fn main() { println!(\"{} {}\", one::JOBS, two::JOBS); }"),
        ("meeting/empty", "")
    ])?;
    let output = check(sandbox.command("app", &["run", "-j", "2"]).env("MEETING", sandbox.root.join("meeting")))?;
    assert_eq!(text(&output.stdout), "2 2");
    assert_eq!(compiled(&output).len(), 5);

    for jobs in ["0", "many"] { assert!(fails(&mut sandbox.command("app", &["build", "--jobs", jobs]))?.contains("number of jobs")); }
    assert!(fails(sandbox.command("app", &["build"]).env("CARGO_BUILD_JOBS", "0"))?.contains("number of jobs"));
    Ok(())
}

#[test]
fn messages_of_packages_are_not_mixed() -> anyhow::Result<()> {
    let sandbox = Sandbox::new("messages")?;
    let code = (0..40).map(|index| format!("fn unused_{index}() {{}}\n")).collect::<String>();
    let names = ["one", "two", "three", "four"];
    write_packages(&sandbox, &names.map(|name| (name, code.as_str())))?;
    sandbox.write(&[("Cargo.toml", "[workspace]\nmembers = [\"app\", \"one\", \"two\", \"three\", \"four\"]\nresolver = \"2\"")])?;

    // compiling and checking show every warning of a package before those of another one
    for command in ["build", "check"] {
        let output = sandbox.ingot("", &[command, "--workspace", "-j", "4"])?;
        let messages = text(&output.stderr);
        let mut shown = messages
            .lines()
            .filter_map(|line| line.split_once("--> ")?.1.split_once("/src/lib.rs"))
            .map(|(folder, _)| folder.rsplit('/').next().unwrap_or_default())
            .collect::<Vec<_>>();
        assert_eq!(shown.len(), 160, "{messages}");
        shown.dedup();
        shown.sort();
        assert_eq!(shown, ["four", "one", "three", "two"]);
    }
    Ok(())
}

#[test]
fn an_error_stops_the_build_but_keeps_finished_work() -> anyhow::Result<()> {
    let sandbox = Sandbox::new("error")?;
    write_packages(&sandbox, &[("bad", "pub fn broken() -> u8 { \"text\" }"), ("slow", "")])?;

    // the broken package waits for the script, which takes longer than its error
    let bad_script = r#"fn main() {
        let log = std::env::var("LOG").unwrap();
        for _ in 0..500 {
            if std::path::Path::new(&log).exists() { return }
            std::thread::sleep(std::time::Duration::from_millis(20));
        }
        panic!("the slow script never started");
    }"#;
    let slow_script = r#"fn main() {
        use std::io::Write;
        let log = std::env::var("LOG").unwrap();
        let mut file = std::fs::File::options().create(true).append(true).open(log).unwrap();
        writeln!(file, "started").unwrap();
        std::thread::sleep(std::time::Duration::from_secs(3));
        writeln!(file, "ended").unwrap();
    }"#;
    sandbox.write(&[("bad/build.rs", bad_script), ("slow/build.rs", slow_script)])?;
    let log = sandbox.root.join("log");
    let messages = fails(sandbox.command("app", &["build", "-j", "2"]).env("LOG", &log))?;
    assert!(messages.contains("mismatched types") && messages.contains("Failed to compile \"bad\""), "{messages}");
    assert_eq!(fs::read_to_string(&log)?, "started\nended\n");
    for name in ["] slow", "] app"] {
        assert!(!messages.lines().any(|line| line.starts_with("Compiling") && line.ends_with(name)), "{messages}");
    }

    // the script does not run again
    sandbox.write(&[("bad/src/lib.rs", "")])?;
    check(sandbox.command("app", &["build", "-j", "2"]).env("LOG", &log))?;
    assert_eq!(fs::read_to_string(&log)?, "started\nended\n");
    Ok(())
}

#[test]
fn several_builds_share_the_work() -> anyhow::Result<()> {
    let sandbox = Sandbox::new("processes")?;
    let names = ["a", "b", "c", "d", "e", "f"];
    let url = format!("file://{}", sandbox.root.join("dep").display());
    for (index, name) in names.iter().enumerate() {
        // each package needs the one before the last one, so there are two chains
        let needs = index.checked_sub(2).map_or(String::new(), |need| format!("[dependencies]\n{0} = {{ path = \"../{0}\" }}", names[need]));
        sandbox.write(&[(&format!("dep/{name}/Cargo.toml"), &manifest(name, &needs)), (&format!("dep/{name}/src/lib.rs"), "")])?;
        sandbox.write(&[(&format!("dep/{name}/build.rs"), "fn main() {}")])?;
    }
    sandbox.commit("dep")?;
    let projects = ["first", "second", "third"];
    for project in projects {
        let dependencies = names.map(|name| format!("{name} = {{ git = {url:?} }}\n")).concat();
        sandbox.write(&[
            (&format!("{project}/Cargo.toml"), &manifest(project, &format!("[dependencies]\n{dependencies}"))),
            (&format!("{project}/src/main.rs"), "fn main() {}")
        ])?;
    }

    // start them together, with fewer slots than packages that are ready
    let builds = projects
        .iter()
        .map(|project| Ok(sandbox
            .command(project, &["build", "-j", "1"])
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()?))
        .collect::<anyhow::Result<Vec<_>>>()?;
    let mut all = Vec::new();
    for build in builds {
        let output = finish(build)?;
        assert!(output.status.success(), "{}", text(&output.stderr));
        all.extend(compiled(&output));
    }

    // every library and script was compiled by only one of them
    assert_eq!(all.len(), 2 * names.len() + projects.len(), "{all:?}");
    Ok(())
}

/// Starts a registry with the package `published`, named `test` in the config of cargo.  It ends with the test program.
fn start_registry(sandbox: &Sandbox) -> anyhow::Result<()> {
    // pack the package like cargo does
    let mut archive = tar::Builder::new(flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::fast()));
    for (path, content) in [("Cargo.toml", manifest("published", "")), ("src/lib.rs", "pub const N: u8 = 7;".to_string())] {
        let mut header = tar::Header::new_gnu();
        header.set_size(content.len() as u64);
        header.set_mode(0o644);
        header.set_cksum();
        archive.append_data(&mut header, format!("published-0.1.0/{path}"), content.as_bytes())?;
    }
    let archive = archive.into_inner()?.finish()?;
    let checksum = <sha2::Sha256 as sha2::Digest>::digest(&archive)
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect::<String>();

    // answer one request after another
    let listener = TcpListener::bind("127.0.0.1:0")?;
    let url = format!("http://{}", listener.local_addr()?);
    let config = format!("{{\"dl\": \"{url}/dl\"}}");
    let index = format!(
        "{{\"name\": \"published\", \"vers\": \"0.1.0\", \"deps\": [], \"features\": {{}}, \"cksum\": \"{checksum}\", \"yanked\": false}}\n"
    );
    thread::spawn(move || {
        for stream in listener.incoming() {
            let Ok(mut stream) = stream else { continue };
            let mut request = Vec::new();
            let mut buffer = [0; 1024];
            while !request.windows(4).any(|bytes| bytes == b"\r\n\r\n") {
                match stream.read(&mut buffer) {
                    Ok(count) if count > 0 => request.extend_from_slice(&buffer[..count]),
                    _ => break
                }
            }
            let request = String::from_utf8_lossy(&request).into_owned();
            let path = request.split(' ').nth(1).unwrap_or_default();
            let (status, body) = match path {
                "/index/config.json" => ("200 OK", config.as_bytes()),
                "/index/pu/bl/published" => ("200 OK", index.as_bytes()),
                path if path.starts_with("/dl/published") => ("200 OK", archive.as_slice()),
                _ => ("404 Not Found", &[][..])
            };
            let head = format!("HTTP/1.1 {status}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n", body.len());
            let _ = stream.write_all(head.as_bytes()).and_then(|()| stream.write_all(body));
        }
    });
    sandbox.write(&[("cargo-home/config.toml", &format!("[registries.test]\nindex = \"sparse+{url}/index/\""))])
}

#[test]
fn messages_show_what_was_done_without_using_stdout() -> anyhow::Result<()> {
    let sandbox = Sandbox::new("progress")?;
    start_registry(&sandbox)?;
    let dependencies = "[dependencies]\npublished = { version = \"0.1\", registry = \"test\" }\nmacros = { path = \"../macros\" }";
    let macros = r#"#[proc_macro] pub fn noisy(_: proc_macro::TokenStream) -> proc_macro::TokenStream {
        println!("from the macro");
        "7".parse().unwrap()
    }"#;
    sandbox.write(&[
        ("macros/Cargo.toml", &manifest("macros", "[lib]\nproc-macro = true")),
        ("macros/src/lib.rs", &format!("extern crate proc_macro;\n{macros}")),
        ("app/Cargo.toml", &manifest("app", dependencies)),
        ("app/src/main.rs", "fn main() { println!(\"{}\", published::N + macros::noisy!()); }")
    ])?;

    /// Gets the messages without the time and the paths, those of parallel steps have no fixed order.
    fn lines(output: &Output) -> Vec<String> {
        let mut lines = text(&output.stderr)
            .lines()
            .map(|line| line.split(" in ").next().unwrap_or(line).to_string())
            .filter(|line| !line.starts_with("Running "))
            .collect::<Vec<_>>();
        lines.sort();
        lines
    }

    // the macro runs in the compiler, so what it prints is not the output of the program
    let first = sandbox.ingot("app", &["run", "-j", "1"])?;
    assert_eq!(text(&first.stdout), "14");
    let messages = lines(&first);
    let expected = [
        "Compiling [3/3] app", "Downloaded published v0.1.0", "Finished `dev` profile [unoptimized + debuginfo]",
        "Resolved 2 dependencies", "from the macro"
    ];
    for line in expected { assert!(messages.iter().any(|message| message == line), "{line}: {messages:?}"); }
    assert_eq!((messages.len(), compiled(&first).len()), (7, 3), "{messages:?}");
    assert!(!text(&first.stderr).contains('\x1b'));

    // nothing is left to do
    let second = sandbox.ingot("app", &["run"])?;
    let expected = ["Finished `dev` profile [unoptimized + debuginfo]", "Resolved 2 dependencies", "Reused 3 of 3 crates"];
    assert_eq!((text(&second.stdout).as_str(), lines(&second)), ("14", expected.map(String::from).to_vec()));

    // other commands have no output of their own either
    let release = sandbox.ingot("app", &["check", "--release"])?;
    assert!(lines(&release).contains(&"Finished `release` profile [optimized]".to_string()));
    for args in [vec!["check"], vec!["build"], vec!["test", "--no-run"], vec!["clean"]] {
        assert_eq!(sandbox.stdout("app", &args)?, "", "{args:?}");
    }
    Ok(())
}
