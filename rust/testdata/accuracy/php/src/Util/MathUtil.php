<?php

namespace Util;

class MathUtil
{
    public function add(int $a, int $b): int
    {
        return self::scale($a + $b);
    }

    private static function scale(int $n): int
    {
        return $n * 2;
    }

    private static function unusedHelper(int $x): int
    {
        return $x - 1;
    }
}
