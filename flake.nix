{
  # The tools the `aws-lambda` and `aws-sam` helpers run. A consumer adds
  # `packages.<system>.lambda-build-tools` to its devshell, next to a Rust
  # toolchain with the Lambda targets it builds for.
  inputs.nixpkgs.url = "github:NixOS/nixpkgs/nixos-unstable";

  outputs =
    { self, nixpkgs }:
    {
      packages =
        nixpkgs.lib.genAttrs
          [
            "x86_64-linux"
            "aarch64-linux"
            "aarch64-darwin"
          ]
          (
            system:
            let
              pkgs = nixpkgs.legacyPackages.${system};
            in
            rec {
              # nixpkgs' cargo-lambda brings the zig it links with; cmake and
              # make build aws-lc-sys with the builder `lambda_build_env`
              # selects.
              lambda-build-tools = pkgs.buildEnv {
                name = "lambda-build-tools";
                paths = [
                  pkgs.cargo-lambda
                  pkgs.cmake
                  pkgs.gnumake
                ];
              };
              default = lambda-build-tools;
            }
          );
    };
}
