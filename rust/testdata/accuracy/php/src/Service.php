<?php

namespace Acme;

use Acme\Helper;

class Service {
    public function compute(int $n): int {
        $base = Helper::doubleValue($n);
        return $this->refine($base);
    }

    private function refine(int $x): int {
        return $x + 2;
    }

    private function deadServiceMethod(): int {
        return 0;
    }
}
