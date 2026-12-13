{
  inputs.data = {
    url = "path:./missing";
    flake = false;
  };
  outputs = { self, data }: { value = 1; };
}
