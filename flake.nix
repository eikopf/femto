{
  description = "Femto Rust reader development environment";
  inputs.nixpkgs.url = "github:NixOS/nixpkgs/nixpkgs-unstable";
  outputs = { nixpkgs, ... }:
    let
      systems = [ "x86_64-linux" "aarch64-linux" ];
    in {
      devShells = nixpkgs.lib.genAttrs systems (system:
        let pkgs = import nixpkgs { inherit system; };
        in {
          default = pkgs.mkShell {
            packages = with pkgs; [ cargo rustc rustfmt clippy pkg-config ripgrep (python3.withPackages (p: [p.pillow])) ];
            nativeBuildInputs = with pkgs; [ xorg-server xauth xdotool ];
            LD_LIBRARY_PATH = pkgs.lib.makeLibraryPath (with pkgs; [ libx11 libxcursor libxrandr libxkbcommon wayland ]);
            FEMTO_TEST_FONT = "${pkgs.dejavu_fonts}/share/fonts/truetype/DejaVuSerif.ttf";
          };
        });
    };
}

