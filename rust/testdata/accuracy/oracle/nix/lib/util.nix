let
  helper = x: x + 1;
  deadHelper = x: x * 2;
in
{
  run = helper 41;
}
