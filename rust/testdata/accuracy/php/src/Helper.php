<?php

namespace Acme;

class Helper {
    public static function doubleValue(int $x): int {
        return $x * 2;
    }

    public static function formatValue(int $x): string {
        return "v=" . $x;
    }
}
