use std::env;

/// Variables that describe the tools and libraries of this machine.  Shared results can depend on them.
const EXPECTED: [&str; 31] = [
    "PATH", "HOME", "SDKROOT", "DEVELOPER_DIR", "TOOLCHAINS", "MACOSX_DEPLOYMENT_TARGET", "RUSTC_BOOTSTRAP",
    "SOURCE_DATE_EPOCH", "CPATH", "C_INCLUDE_PATH", "CPLUS_INCLUDE_PATH", "LIBRARY_PATH", "COMPILER_PATH",
    "INCLUDE", "LIB", "LIBPATH", "LD_LIBRARY_PATH", "LIBCLANG_PATH", "LLVM_CONFIG_PATH", "CLANG_PATH",
    "VCPKG_ROOT", "VCINSTALLDIR", "VSCMD_ARG_TGT_ARCH", "WINDOWSSDKDIR", "WINDOWSSDKVERSION", "DOCS_RS",
    "CARGO", "RUSTC", "RUSTDOC", "RUST_BACKTRACE", "NUM_JOBS"
];

/// The same, but these can also have a target or another ending, for example `CC_aarch64-apple-darwin`.
const EXPECTED_FAMILIES: [&str; 15] = [
    "CC", "CXX", "AR", "AS", "LD", "NM", "RANLIB", "CFLAGS", "CXXFLAGS", "CPPFLAGS", "LDFLAGS", "ARFLAGS",
    "RANLIBFLAGS", "PKG_CONFIG", "CMAKE"
];

/// Parts of names that are used for passwords and similar values.
const SECRET_PARTS: [&str; 10] = [
    "TOKEN", "SECRET", "PASSWORD", "PASSWD", "PASSPHRASE", "CREDENTIAL", "APIKEY", "API_KEY", "ACCESS_KEY",
    "PRIVATE_KEY"
];

/// Checks if a shared result can depend on the value of an environment variable.
///
/// Everything else could be specific to a project or secret, so results that read it stay in the `target`
/// of the project.
///
/// # Parameters
/// * name: Name of the variable.
pub fn is_expected(name: &str) -> bool {
    let name = name.to_uppercase();
    if EXPECTED.contains(&name.as_str()) { return true }
    if is_secret(&name) { return false }

    // these can be different for the host and the target
    let name = ["HOST_", "TARGET_"]
        .iter()
        .find_map(|prefix| name.strip_prefix(prefix))
        .unwrap_or(&name);
    EXPECTED_FAMILIES.iter().any(|family| {
        name.strip_prefix(family).is_some_and(|rest| rest.is_empty() || rest.starts_with('_'))
    })
}

/// Checks if a variable probably has a secret, by its name.
///
/// # Parameters
/// * name: Name of the variable.
pub fn is_secret(name: &str) -> bool {
    let name = name.to_uppercase();
    SECRET_PARTS.iter().any(|part| name.contains(part)) || name.ends_with("_KEY")
}

/// Lists the variables that are set and probably have a secret.  Nothing that is shared can see them.
pub fn secret_variables() -> Vec<String> {
    env::vars_os()
        .filter(|(_, value)| !value.is_empty())
        .filter_map(|(name, _)| name.into_string().ok())
        .filter(|name| is_secret(name))
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn knows_the_variables_of_compilers() {
        for name in ["PATH", "CC", "CC_aarch64-apple-darwin", "HOST_CFLAGS", "TARGET_AR", "PKG_CONFIG_PATH", "CMAKE_GENERATOR"] {
            assert!(is_expected(name), "{name}");
        }
        for name in ["CCACHE", "MY_VALUE", "CC_TOKEN", "GITHUB_TOKEN", "HOST_NAME", "DATABASE_URL"] {
            assert!(!is_expected(name), "{name}");
        }
    }

    #[test]
    fn finds_secrets_by_their_name() {
        for name in ["GITHUB_TOKEN", "db_password", "AWS_SECRET_ACCESS_KEY", "OPENAI_API_KEY", "SIGNING_KEY"] {
            assert!(is_secret(name), "{name}");
        }
        for name in ["PATH", "KEYBOARD", "CARGO_HOME"] { assert!(!is_secret(name), "{name}"); }
    }
}
