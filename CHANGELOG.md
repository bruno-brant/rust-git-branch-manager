# Changelog

All notable changes to this project are documented here.
## [0.10.0] - 2026-12-17


### 💥 Breaking

- Rename the tool to gibrama


### 🔧 Miscellaneous

- Finish the rename without leaving manual steps



## [0.9.1] - 2026-11-30


### ⚡ Performance

- Bound the merged-branch walk by how far back branches reach


### 📝 Documentation

- Put Install at the top of the README



## [0.9.0] - 2026-11-30


### ✨ Features

- Show the branch list before the history scan finishes



## [0.8.0] - 2026-11-26


### ✨ Features

- Add -v to print the version



## [0.7.0] - 2026-11-23


### ⚡ Performance

- Resolve merged status in one history walk


### ✨ Features

- Exit after switching branches



## [0.6.0] - 2026-10-01


### ✨ Features

- Notice newer releases, and install them on request



## [0.5.0] - 2026-09-30


### ✨ Features

- Show a spinner while deleting, and stop the UI freezing


### 📝 Documentation

- Add status badges to the README



## [0.4.0] - 2026-09-30


### ✨ Features

- Enter switches branch, d deletes



## [0.3.0] - 2026-09-15


### ✨ Features

- Add install scripts for macOS, Linux and Windows


### 📝 Documentation

- Document downloading and unpacking the release binaries
- Resolve the latest version in the install snippets



## [0.2.0] - 2026-09-10


### ✨ Features

- Add branch switching with worktree awareness


### 👷 CI

- Cut releases with release-plz, driven by gitmoji
- Allow running the release build by hand, without publishing
- Fix the release-plz action reference


### 📌 Dependencies

- Pin cargo-deb to 3.x in the release workflow
- Build the glibc Linux binary on Ubuntu 22.04 to lower its floor


### 📦 Build & packaging

- Add Debian package to releases and name assets by platform
- Ship a static musl Linux build; drop Debian packaging


