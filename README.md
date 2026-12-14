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
