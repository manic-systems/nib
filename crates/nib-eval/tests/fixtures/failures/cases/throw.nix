let
  f = x: throw "nope ${x}";
in
{
  a = f "z";
}
