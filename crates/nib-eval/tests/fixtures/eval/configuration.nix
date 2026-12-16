{ config, pkgs, ... }:
{
  services.web.enable = true;
  services.web.prot = 8080;
  services.web.packages = [
    pkgs.helo
    pkgs.curl
  ];
}
