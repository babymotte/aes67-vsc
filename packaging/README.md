# Packaging

Packages of ALSA mode for Linux distributions. The kernel module and the application are separate packages, because the module changes rarely and DKMS has to rebuild it whenever its package changes.

| Directory      | Contents                                                                                     |
| -------------- | -------------------------------------------------------------------------------------------- |
| [`alsa`](alsa) | What the application's package has in common on every distribution                           |
| [`aur`](aur)   | `PKGBUILD`s for the [AUR](https://aur.archlinux.org): `snd-aes67vsc-dkms`, `aes67-alsa-vsc-bin` |

## Differences from `install-alsa.sh`

- Everything is installed below `/usr` instead of `/usr/local`; only `config.yaml` and `ptp4l.conf` are in `/etc/aes67-alsa-vsc`.
- Installing starts nothing. The service is `aes67-alsa-vsc`; `aes67-ptp4l@<interface>` runs `ptp4l` on an interface.
- No users are added to groups. Users who run PTP or AES67 tools themselves need the `ptp` and `audio` groups.

## Switching from `install-alsa.sh`

Both can't be installed at once. Remove the script's installation first; the configuration, including `config.yaml`, is kept and used by the package:

```sh
./uninstall-alsa.sh
sudo systemctl disable --now 'ptp4l@<interface>.service'   # for each interface; replaced by aes67-ptp4l@
```

## Releasing to the AUR

Once the release's archives are on GitHub:

```sh
packaging/aur/prepare.sh 5.0.4
```

This updates the versions and checksums in the `PKGBUILD`s and puts the complete packages into `target/aur`. Test them with `makepkg -si` there, the module first, then copy the files, including `.SRCINFO`, to the packages' AUR repositories, commit and push.

- The module's package is only updated when the module's version changed. `prepare.sh` fails if its source changed without a new version.
- If only the packaging changed, increase `pkgrel` and run `prepare.sh` without a version.
- Don't move a release's tag after publishing: the checksums would no longer match, and the packages could not be installed.
