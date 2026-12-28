# Ingot
The goal of this project is to build a rust build system designed for shared builds
and remote builds to allow for quicker cheaper builds than what is allowed for by
traditional cargo build setups.

For this, we are employing two techniques:
1. shared build repositories storing rlib and rmeta files in either remote locations
   or to a local cache in a similar fashion to maven.
2. allow for all dependency targets (path, cargo, or git) to cache to repositories for
   easy reuse (note: some repositories will have to be read only to users).

How do we make working with local and remote files the same everywhere:
A project called `nebfs` allows us to work with any file local, http, s3 or otherwise
using a single common API.

## Building and using ingot
Build ingot with cargo, then use it in the folder of any cargo project:

```bash
cargo build --release
```

These commands work like the ones of cargo. Finished programs are in `target/debug` of your
project, and examples in `target/debug/examples`. With `--release` they are in `target/release`.

| Command | What it does |
| --- | --- |
| `ingot build` | Compiles the library and programs |
| `ingot run` | Compiles a program and starts it, arguments for it come after `--` |
| `ingot check` | Looks for errors without creating the final files |
| `ingot test` | Runs unit tests, integration tests and the examples in the documentation |
| `ingot bench` | Runs the benchmarks |
| `ingot add` | Adds dependencies to `Cargo.toml` |
| `ingot update` | Selects newer versions of the dependencies |

While it works, ingot shows what is resolved, downloaded, compiled and reused, and at the end the
profile and the time. A terminal also gets a bar with the crates that are compiled at the moment.
All of this goes to stderr, so stdout only has the output of your own program:

```text
Resolved 2 dependencies
Downloaded semver v1.0.28
Compiling [2/3] semver
Compiling [3/3] app
Reused 1 of 3 crates
Finished `dev` profile [unoptimized + debuginfo] in 0.62s
```

### Choosing what to build
A package can have a library, several programs, integration tests, examples and benchmarks. They are
found in the same folders and with the same `Cargo.toml` sections as in cargo, for example
`src/bin/` and `[[bin]]`.

| Option | What is used | Commands |
| --- | --- | --- |
| `--bin <name>`, `--example <name>` | One program or example | All |
| `--lib`, `--bins`, `--examples` | The library, every program or every example | All except `run` |
| `--test <name>` | One integration test | `test` |
| `--doc` | Only the examples in the documentation | `test` |
| `--bench <name>` | One benchmark | `bench` |

If a package has several programs, `ingot run` needs `--bin`, or `default-run` in the `[package]`
section of `Cargo.toml`.

### Adding and updating dependencies
`ingot add` uses the newest version of a crate unless you name one, and keeps the comments and format
of your `Cargo.toml`. If the dependencies cannot be used together, the file is not changed:

```bash
ingot add semver serde@1.0 --features serde/derive
```

| Option | What it does |
| --- | --- |
| `--dev`, `--build` | Adds to the `dev-dependencies` or `build-dependencies` |
| `-F`, `--features <list>` | Enables features, written as `crate/feature` if you add several crates |
| `--no-default-features` | Turns the default features off |
| `--optional` | Only uses the dependency if a feature enables it |
| `--rename <name>` | Uses the crate with another name |
| `--path <folder>` | Adds a local package, its name can be left out |
| `--git <url>` | Uses a git repository, with `--branch`, `--tag` or `--rev` if needed |
| `--registry <name>` | Uses another registry than crates.io |
| `--dry-run` | Shows what would be added, without checking if the dependencies work together |
| `-p`, `--package <name>` | Chooses the member of a workspace to change |

A crate in `workspace.dependencies` is inherited if you do not name a version. For a crate that already
is a dependency, only what you name is changed. A new path or git repository replaces its old version.

`ingot update` selects the newest versions that your `Cargo.toml` allows. Name crates to only update
those, for example `ingot update serde syn@1`, and use `--dry-run` to only see what would change. The versions are saved in `target/ingot.lock`, your
`Cargo.lock` is never changed. If you have one, its versions are used again after it changes or after
`ingot clean`. Git dependencies do not need this, every build looks for new commits.

### Running tests and benchmarks
Add a text to only run the tests with that in their name, and arguments for the test programs after
`--`. With a text, the examples in the documentation are left out:

```bash
ingot test parses_numbers -- --nocapture
```

ingot stops at the first program with a failed test, use `--no-fail-fast` to run all of them.
`--no-run` only compiles the tests. Both options also work for `ingot bench`.

Dev-dependencies are only used for tests, examples and benchmarks. Their versions are always part
of `ingot.lock`, so testing never changes what `ingot build` uses.

Benchmarks with `harness = false` work, which is what criterion needs. They are compiled with the
`bench` profile, so they are optimized like in cargo.

### Profiles
`--release` optimizes your programs. `--profile <name>` uses another profile, both work for every
command that compiles something. `ingot bench` is always optimized and only has `--profile`.

Profiles are read from the `[profile.*]` sections of the `Cargo.toml` of your workspace, with the
same settings and defaults as in cargo. Overrides for `package.<name>`, `package."*"` and
`build-override` work too:

```toml
[profile.release]
lto = "thin"

[profile.dev.package."*"]
opt-level = 2

[profile.profiling]
inherits = "release"
debug = true
```

Programs of a custom profile are in a folder with its name, here `target/profiling`. There are two
differences to cargo: `split-debuginfo = "unpacked"` does the same as `"packed"`, and profiles in
`.cargo/config.toml` or `CARGO_PROFILE_*` variables are ignored.

### Parallel compiling
Packages that do not need each other are compiled at the same time. `-j <n>` or `--jobs <n>` sets how
many compilers and build scripts can run at once, the default is one for each core of your computer.
As in cargo, a negative number leaves that many cores free, and `build.jobs` in cargo's config or
`CARGO_BUILD_JOBS` change the default. The threads of the compilers count too, except on Windows.

After an error nothing new starts, and what already runs can finish. Several ingots can build at the
same time, they share their work and never compile the same package twice. Unlike in cargo, a package
starts only after its dependencies are completely compiled.

### Incremental compiling
After a change, only the affected parts of your local packages are compiled again. This is on for
`dev` and `test` and off for `release` and `bench`. Change it with `incremental` in a profile, for all
profiles with `build.incremental` in cargo's config, or with `CARGO_INCREMENTAL=0`. The data is in
the `target` of your project, `ingot clean` deletes it.

### Libraries for other languages
Set `crate-type` in the `[lib]` section to `cdylib`, `staticlib`, `dylib`, `rlib` or several of them.
`ingot build` puts the finished libraries in the same folder as your programs, with the names cargo
uses, for example `target/debug/libgreeting.a`. Other crates always use the `rlib` if there is one.

### Flags for the compiler
These settings of cargo work, both in `.cargo/config.toml` and in variables like `RUSTFLAGS`,
`CARGO_ENCODED_RUSTFLAGS` or `CARGO_TARGET_<TRIPLE>_LINKER`:

```toml
[target.'cfg(target_os = "macos")']
linker = "tools/my-linker"
rustflags = ["-Ctarget-cpu=native"]

[build]
rustflags = ["--cfg", "tokio_unstable"]

[env]
DATABASE = { value = "data/test.db", relative = true }
```

Like in cargo, only one place for flags is used: the environment, then `[target.*]`, then `[build]`.
Packages that are compiled with other flags are saved next to each other in `~/.ingot`, so changing
them back does not compile everything again. If a flag contains a secret of your environment,
nothing that uses it is shared.

### Where files are saved
| What | Where |
| --- | --- |
| Downloaded crates and git repositories | `~/.ingot/sources` |
| Compiled packages from registries and git | `~/.ingot/builds` |
| Compiled local packages | `target/ingot` of the workspace or package they belong to |
| Your programs and the lock file | `target/<profile>` and `target/ingot.lock` of your project |

On Windows, `~` is `%USERPROFILE%`. Set `INGOT_HOME` to use another folder than `~/.ingot`, or
use `--shared-folder` for a single command:

```bash
ingot build --shared-folder /Volumes/builds/ingot
```

Both accept a path or a local `nebfs` path like `local://../builds`. Other backends like `https`
or `s3` are not supported yet, because rustc and git need real files. If a build script on Windows fails because a path is too long, use a short one like `C:\ingot`.

Several builds can run at the same time. Finished files in `~/.ingot` are never deleted
automatically.

### Cleaning up
| Command | What it deletes |
| --- | --- |
| `ingot clean` | The `target` folder of your project or workspace, including `ingot.lock` |
| `ingot clean-all` | Everything ingot saved in the shared folder, for all projects |

`clean-all` works in any folder, uses `INGOT_HOME` and `--shared-folder` like a build, and keeps
files that ingot did not create. Neither command runs while a build uses the folder. Everything
is downloaded and compiled again when it is needed. Without `ingot.lock`, newer versions may be
selected unless you have a `Cargo.lock`.

### Environment variables and secrets
Packages from registries and git are only shared if they do not depend on your environment, apart
from the usual variables of compilers like `CC` or `CFLAGS`. A package that reads any other
variable is saved in the `target` of your project, and so is everything that uses it.

Shared builds cannot see variables that look like secrets, for example `GITHUB_TOKEN`. If a build
script needs one, it runs again for your project only. A build script that reads another variable
without `cargo:rerun-if-env-changed` cannot be noticed, so give secrets a name that contains
`TOKEN`, `SECRET`, `PASSWORD` or `KEY`.

### Registries
Crates can come from other registries than crates.io, with the same settings as in cargo. Add the
registry to `.cargo/config.toml` in your project or home folder:

```toml
[registries.my-company]
index = "sparse+https://crates.example.com/index/"
```

Then use its name in `Cargo.toml`:

```toml
[dependencies]
gearbox = { package = "Gearbox", version = "1.0", registry = "my-company" }
```

Registries with an index in a git repository work too, their `index` is the url of the repository.

If a registry needs a token, save it with `cargo login --registry my-company` or set
`CARGO_REGISTRIES_MY_COMPANY_TOKEN`. Credential providers of cargo can also be used, for one registry
with `credential-provider` or for all of them with `global-credential-providers`:

```toml
[registries.my-company]
index = "sparse+https://crates.example.com/index/"
credential-provider = "cargo:token-from-stdout my-password-manager get crates"
```

`cargo:token`, `cargo:token-from-stdout`, `cargo:macos-keychain`, names from `[credential-alias]` and
external programs like `cargo-credential-1password` are supported. A token is only sent to its own
registry, and only if the registry asks for one. Ingot never saves it.

`cargo:wincred`, `cargo:libsecret` and registries that need asymmetric tokens (`cargo:paseto`) are not
supported.

### Replacing dependencies
A `[patch]` section in the `Cargo.toml` of the workspace, or in `.cargo/config.toml`, replaces a crate
everywhere in the project. It is only used if its version matches what the dependents ask for, and
ingot shows a warning if it is not used:

```toml
[patch.crates-io]
gearbox = { path = "../gearbox" }
```

All crates of a registry can come from somewhere else with `[source]` in `.cargo/config.toml`. The
other source can be a mirror (`registry`), a `local-registry`, or a `directory` that was made with
`cargo vendor`:

```toml
[source.crates-io]
replace-with = "vendored-sources"

[source.vendored-sources]
directory = "vendor"
```

Vendored git dependencies need an `ingot.lock` or `Cargo.lock` with their commit. Git repositories can
only be replaced by a `directory`, and `features` of a patch are ignored.

### Git settings
Repositories are no longer below the folder of your project, so an `includeIf "gitdir:..."` in
your git config does not apply to them. Use `includeIf "hasconfig:remote.*.url:..."` instead.

## Example
Two projects that use the same crates compile them once:

```bash
cd first && ingot run
cd ../second && ingot run
```

Run one program of a package, then only its unit tests:

```bash
ingot run --bin server -- --port 8080
ingot test --bin server
```
