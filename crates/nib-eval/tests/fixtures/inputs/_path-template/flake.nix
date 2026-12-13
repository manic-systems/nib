{
  inputs = {
    sub.url = "path:./sub";
    sub.inputs.data.follows = "data";
    data = {
      url = "path:./data";
      flake = false;
    };
  };
  outputs = { self, sub, data }: { value = sub.value + import (data + "/value.nix"); };
}
