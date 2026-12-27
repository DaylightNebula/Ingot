# Missing cargo features
Features of cargo that ingot does not have yet, from most to least important. This covers the main
features, not every flag. "Tested" was tried in a scratch project, "Code" means that nothing in the
source supports it.

| Done | # | Missing feature | What happens today | Impact | Checked |
| :---: | ---: | --- | --- | --- | --- |
| [x] | 1 | `lib.rs` and `main.rs` in one package | Compile error, the program can't find its own library | High | Tested |
| [x] | 2 | `[[bin]]` and `src/bin/` | Custom paths fail; extra programs are silently skipped | High | Tested |
| [ ] | 3 | `--release` and `[profile.*]` | Always uses fixed dev settings | High | Tested (profile), code (flag) |
| [x] | 4 | `test`, including dev-dependencies and doc tests | Prints a TODO message | High | Tested |
| [ ] | 5 | Parallel compiling | Packages compile one at a time | High | Code |
| [ ] | 6 | `[patch]` | Silently builds the original crate | High | Tested |
| [ ] | 7 | Incremental compiling | Any change recompiles the whole crate | Medium | Code |
| [ ] | 8 | `rustflags`, custom linkers and `[env]` in cargo's config | Ignored | Medium | Tested (`rustflags`), code (rest) |
| [ ] | 9 | Library `crate-type` (`cdylib`, `staticlib`) | Builds an `.rlib` instead | Medium | Tested (`cdylib`) |
| [x] | 10 | Examples and benches | Not built, and there is no `bench` command | Medium | Code |
| [ ] | 11 | `[source]` replacement (mirrors, vendoring) | Ignored | Medium | Code |
| [ ] | 12 | Other credential providers, such as the macOS keychain | Error that says how to set a token | Low | Code |
| [ ] | 13 | Registry indexes in git | Clear error | Low | Tested |
| [ ] | 14 | Better stdout messages to track build progress | Lacking | Low | Tested |
