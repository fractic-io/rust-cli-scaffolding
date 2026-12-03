{
  # The programs the `aws-lambda` helpers run. A consumer adds
  # `packages.<system>.lambda-build-tools` to its devshell, next to a Rust
  # toolchain with the Lambda targets it builds for.
  #
  # Unstable until a stable channel's SAM translator accepts `SecurityPolicy`
  # and `EndpointAccessMode` on an `AWS::Serverless::Api`.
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

              # nixpkgs builds the SAM CLI with aws-lambda-builders 1.61, whose
              # Rust workflow refuses to run without a flag that SAM no longer
              # passes. SAM itself requires 1.68.
              python3 = pkgs.python3.override {
                packageOverrides = pyFinal: pyPrev: {
                  aws-lambda-builders = pyPrev.aws-lambda-builders.overridePythonAttrs (old: rec {
                    version = "1.68.0";
                    src = pkgs.fetchFromGitHub {
                      owner = "aws";
                      repo = "aws-lambda-builders";
                      tag = "v${version}";
                      hash = "sha256-iHlRxtHrLBA2/XXBf7iIaGV9eLOnFYvshnfbTmkJ0q0=";
                    };
                    postPatch = builtins.replaceStrings [ old.version ] [ version ] (old.postPatch or "");
                    doCheck = false;
                  });
                };
              };
              aws-sam-cli = pkgs.aws-sam-cli.override { inherit python3; };
            in
            rec {
              # `sam_build` runs the SAM CLI, which builds Rust functions with
              # cargo-lambda; `cargo_lambda_build_to_s3` runs cargo-lambda
              # directly. nixpkgs' cargo-lambda brings the zig it links with;
              # cmake and make build aws-lc-sys with the builder
              # `lambda_build_env` selects.
              lambda-build-tools = pkgs.buildEnv {
                name = "lambda-build-tools";
                paths = [
                  aws-sam-cli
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
