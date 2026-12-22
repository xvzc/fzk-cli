{ pkgs, ... }:

{
  languages.rust = {
    enable = true;
    channel = "stable";

    components = [
      "rustc"
      "cargo"
      "clippy"
      "rustfmt"
      "rust-analyzer"
    ];

    lld.enable = true;
  };

  packages = with pkgs; [
    cargo-nextest
    cargo-edit
    cargo-expand
  ];

  enterShell = # sh
    ''
      export name="devenv:fzk-cli";
      rustc --version
      cargo --version
    '';
}
