# openSUSE (Open Build Service)

openSUSE users install from a project on the [Open Build Service](https://build.opensuse.org)
(OBS), so `zypper up` brings every release. OBS builds `packaging/proton-drive-linux.spec`, the
same spec COPR builds, from the three sources it names: the tag archive, the vendored crates and
the Places basemap. OBS builds without network, so all three are committed with the spec.

## Releasing a new version

`.github/workflows/obs.yml` does this automatically:

- **On a release tag**, `release.yml` calls it after the GitHub release is published, once the
  `OBS_PROJECT` repository variable is set. It writes the version into the spec, downloads the
  sources, commits them to the OBS package with `osc`, and waits for the builds, so a failed
  build fails the release workflow.
- **By hand**, run the workflow from the Actions tab with a version. The release must already
  have its vendor tarball.

## Setting it up

1. Create a project on build.opensuse.org, such as `home:narrrl:proton-drive-linux`, and a
   package `proton-drive-linux` in it.
2. Add the repositories `openSUSE_Tumbleweed` and `openSUSE_Slowroll`, each for `x86_64` and
   `aarch64`. Leap's Rust is older than the `rust >= 1.99` the spec needs.
3. Add the repository secrets `OBS_USER` and `OBS_PASSWORD` (an account that may commit to the
   project), and the repository variable `OBS_PROJECT` with the project's name.

Users then add the repository once:

```bash
sudo zypper addrepo https://download.opensuse.org/repositories/home:/narrrl:/proton-drive-linux/openSUSE_Tumbleweed/home:narrrl:proton-drive-linux.repo
sudo zypper install proton-drive-linux
```

OBS signs the packages and the repository with the project's own key, which zypper asks to
trust when the repository is added.
