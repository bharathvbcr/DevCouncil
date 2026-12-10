<?php

namespace Other;

class Decoy {
    public static function doubleValue(int $x): int {
        return $x * 3;
    }

    private function refine(int $x): int {
        return $x - 1;
    }
}
