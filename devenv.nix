{pkgs, ...}: {
  # Workflow tooling: bun (evals/*.mjs) and shellcheck (scripts/*.sh).
  languages.rust.enable = true;
  languages.javascript = {
    enable = true;
    bun = {
      enable = true;
      # nixpkgs has no 1.5 yet; use pkgs.bun once it does.
      package = pkgs.bun.overrideAttrs (old: rec {
        version = "1.5.0";
        src = passthru.sources.${pkgs.stdenv.hostPlatform.system};
        passthru =
          old.passthru
          // {
            sources = {
              x86_64-linux = pkgs.fetchurl {
                url = "https://github.com/oven-sh/bun/releases/download/bun-v${version}/bun-linux-x64.zip";
                hash = "sha256-qIJw1DASw90L9B8Zd691OFHDg7F5yImuHbqCLENTO44=";
              };
              aarch64-linux = pkgs.fetchurl {
                url = "https://github.com/oven-sh/bun/releases/download/bun-v${version}/bun-linux-aarch64.zip";
                hash = "sha256-JPAjC8twdHz0iSAZeiK6TgV9Z2NjgaOnZLanf3Bi8Vk=";
              };
            };
          };
      });
    };
  };

  packages =
    [pkgs.shellcheck]
    # For evals/when-idle.mjs.
    ++ pkgs.lib.optional pkgs.stdenv.hostPlatform.isLinux pkgs.swayidle;

  # Secrets and local overrides come from the gitignored .env file. See .env.example.
  dotenv.enable = true;

  scripts.check.exec = ''
    set -e
    cd "$DEVENV_ROOT"
    scripts/commit-lint-test.sh
    bun test evals
    bun lint --max-warnings=0 evals
    shellcheck scripts/*.sh .githooks/commit-msg
    # Rust: see docs/rust-style.md.
    cargo fmt --check
    cargo clippy --workspace --all-targets --all-features -- -D warnings
    cargo test --workspace --all-features
    RUSTDOCFLAGS="-D warnings" cargo doc --workspace --no-deps
  '';

  enterShell = ''
    echo "project-template devenv: run 'check' for the self-checks"
  '';

  # devenv installs these into .git/hooks, so do not set core.hooksPath (git-hooks.nix refuses to install then).
  git-hooks.hooks = {
    commit-lint = {
      enable = true;
      name = "commit-lint";
      description = "Conventional Commits subject check";
      entry = "scripts/commit-lint.sh";
      stages = ["commit-msg"];
      always_run = true;
    };
    shellcheck = {
      enable = true;
      excludes = ["^\\.githooks/" "^\\.envrc$"];
    };
  };
}
