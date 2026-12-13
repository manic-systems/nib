let
  f = x: x.missing + 1;
  g = y: f { a = y; };
in
{
  result = builtins.addErrorContext "while doing the thing" (g 3);
}
