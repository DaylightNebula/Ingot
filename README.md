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
project, and examples in `target/debug/examples`.

| Command | What it does |
| --- | --- |
| `ingot build` | Compiles the library and programs |
| `ingot run` | Compiles a program and starts it, arguments for it come after `--` |
| `ingot check` | Looks for errors without creating the final files |
| `ingot test` | Runs unit tests, integration tests and the examples in the documentation |
| `ingot bench` | Runs the benchmarks |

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

Benchmarks with `harness = false` work, which is what criterion needs. There is no release profile
yet, so **benchmarks are compiled without optimizations** like everything else. Only compare
their results with each other, not with those of `cargo bench`.

### Where files are saved
| What | Where |
| --- | --- |
| Downloaded crates and git repositories | `~/.ingot/sources` |
| Compiled packages from registries and git | `~/.ingot/builds` |
| Compiled local packages | `target/ingot` of the workspace or package they belong to |
| Your programs and the lock file | `target/debug` and `target/ingot.lock` of your project |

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

If a registry needs a token, save it with `cargo login --registry my-company` or set
`CARGO_REGISTRIES_MY_COMPANY_TOKEN`. Tokens from other credential providers, like the keychain of
macOS, and indexes in git repositories are not supported yet.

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
