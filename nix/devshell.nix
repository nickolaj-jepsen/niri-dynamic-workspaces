{ self, inputs, ... }:
{
  perSystem = { pkgs, system, ... }: {
    # The default shell plus Umbriel, kept apart so that only the Umbriel
    # smoke test builds a second compositor.
    devShells.umbriel = pkgs.mkShell {
      inputsFrom = [ self.devShells.${system}.default ];
      nativeBuildInputs = [ inputs.umbriel.packages.${system}.default ];
      inherit (self.devShells.${system}.default) NDW_E2E_EGL_VENDOR;
    };

    devShells.default = pkgs.mkShell {
      inputsFrom = [
        self.packages.${system}.default
      ];

      nativeBuildInputs = [
        pkgs.rustc
        pkgs.cargo
        pkgs.clippy
        pkgs.rustfmt

        # justfile: changelog and release recipes
        pkgs.just

        # e2e harness: nested compositor, input injection, screenshots
        pkgs.niri
        pkgs.cage
        pkgs.wtype
        pkgs.grim
        pkgs.wlrctl
        pkgs.jq
        pkgs.dbus
        pkgs.foot

        # e2e/render-readme.sh: a bigger output, and a GUI app behind the overlay
        pkgs.wlr-randr
        pkgs.gnome-text-editor
      ];

      # e2e/harness.sh hands this to the nested niri only; exporting the libglvnd variable would override host GL.
      NDW_E2E_EGL_VENDOR = "${pkgs.mesa}/share/glvnd/egl_vendor.d/50_mesa.json";
    };
  };
}
