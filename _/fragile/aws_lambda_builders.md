---
every: 90d
probe: for c in nixos-unstable $(sed -n 's|.*NixOS/nixpkgs/\(nixos-[0-9.]*\)";|\1|p' flake.nix); do echo "$c $(curl -sf "https://raw.githubusercontent.com/NixOS/nixpkgs/$c/pkgs/development/python-modules/aws-lambda-builders/default.nix" | grep -m1 'version = ')"; done
---
# `lambda-build-tools` builds the SAM CLI with a newer aws-lambda-builders than nixpkgs has

- Where: the `python3` override in `flake.nix`.
- Why: nixpkgs packages aws-lambda-builders 1.61. Its Rust workflow refuses
  to run without a flag that SAM no longer passes, so `sam build` fails on
  every Rust function. SAM requires 1.68, but nixpkgs relaxes that
  requirement, so nothing fails while building the package. The override
  builds 1.68 from its GitHub tag instead. Once nixpkgs moves past 1.68, the
  override becomes a downgrade.
- Remove when: nixpkgs has at least the version that SAM requires (the
  `aws_lambda_builders==` pin in the `pyproject.toml` of the SAM release that
  nixpkgs packages). This must hold on the channel `flake.nix` pins and on
  nixos-unstable, which consumers that make this flake's `nixpkgs` follow
  their own may be on. Then delete the `python3` override, the `override` on
  `aws-sam-cli`, and this entry.
- Check: the probe prints the aws-lambda-builders version on nixos-unstable
  and on the pinned channel. Compare it with the version SAM requires. While
  the override stays, `nix build .#lambda-build-tools --no-link` must
  succeed. A `postPatch` or hash failure there means nixpkgs changed the
  package under the override.
