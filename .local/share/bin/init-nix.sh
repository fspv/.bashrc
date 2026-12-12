#!/usr/bin/env bash

set -uex

if [[ "$(uname)" == "Darwin" ]]; then
    nix-channel --add https://nixos.org/channels/nixpkgs-26.11 nixpkgs
else
    nix-channel --add https://nixos.org/channels/nixos-26.11 nixpkgs
fi

nix-channel --update
