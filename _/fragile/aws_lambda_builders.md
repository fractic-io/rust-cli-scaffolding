---
every: 90d
probe: for c in nixos-unstable $(sed -n 's|.*NixOS/nixpkgs/\(nixos-[0-9.]*\)";|\1|p' flake.nix); do echo "$c $(curl -sf "https://raw.githubusercontent.com/NixOS/nixpkgs/$c/pkgs/development/python-modules/aws-lambda-builders/default.nix" | grep -m1 'version = ')"; done
---
# The Lambda build tools build the SAM CLI with a newer aws-lambda-builders than nixpkgs has

- Where: the `python3` override in `flake.nix`, which `aws-sam-cli` in
  `lambda-build-tools` is built with.
- Why: nixpkgs packages aws-lambda-builders 1.61, whose Rust workflow refuses
  to run without a flag that SAM no longer passes, so `sam build` fails on
  every Rust function. SAM itself requires 1.68, and nixpkgs builds SAM with
  that requirement relaxed, so nothing fails at build time. The override
  rebuilds 1.68 from its GitHub tag. Once nixpkgs moves past 1.68, the
  override downgrades it instead.
- Remove when: aws-lambda-builders in nixpkgs is at least the version SAM
  requires (`aws_lambda_builders==` in `pyproject.toml` of the SAM release
  nixpkgs packages), both on nixos-unstable, which the products' devshells
  use and the flake's `nixpkgs` follows there, and on the stable channel
  `flake.nix` pins. Delete the `python3` override and the `override` on
  `aws-sam-cli`, and this entry.
- Check: the probe prints the aws-lambda-builders version on nixos-unstable
  and on the pinned channel. Compare it with what the SAM release requires.
  While the override stays, `nix build .#lambda-build-tools --no-link` must
  succeed and `sam build` of a Rust function (storyengine `api/v0` through
  its `util.sh`) must get past the cargo-lambda step; a `postPatch` or hash
  failure there means nixpkgs changed the package under the override.
