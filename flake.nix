{
  description = "gitfold - git revisions as a FUSE filesystem";
  inputs.nixpkgs.url = "github:NixOS/nixpkgs/nixos-unstable";
  outputs = { nixpkgs, ... }:
    let
      system = "x86_64-linux";
      pkgs = nixpkgs.legacyPackages.${system};
    in {
      devShells.${system}.default = pkgs.mkShell {
        # inotify-tools: tests/share.sh.
        packages = with pkgs; [ cargo rustc rustfmt clippy gcc fuse3 inotify-tools ];
      };
    };
}
