{ pkgs, ... }:
{
  fixture = {
    oldGreeting = "hi";
    count = 5;
    mode = "loud";
    users.alice.groups = [ "wheel" ];
  };
}
