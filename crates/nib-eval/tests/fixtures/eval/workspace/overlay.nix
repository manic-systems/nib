final: prev: {
  nib-fixture-hello = final.writeText "nib-fixture-hello" "hello";
  nib-fixture-removed = throw "nib-fixture-removed has been removed";
}
