{
  description = "Infernix development inputs (formatter and Home Manager checks)";

  inputs = {
    nixpkgs-dev.url = "github:NixOS/nixpkgs/nixpkgs-unstable";

    treefmt-nix = {
      url = "github:numtide/treefmt-nix";
      inputs.nixpkgs.follows = "nixpkgs-dev";
    };

    # HM modules are checked with a real Home Manager module graph. Keeping
    # this input direct prevents fixtures from accidentally omitting HM's
    # activation options and lib.hm DAG helpers.
    home-manager = {
      url = "github:nix-community/home-manager";
      inputs.nixpkgs.follows = "nixpkgs-dev";
    };
  };

  outputs = _: {};
}
