<?php

namespace Acme;

use Acme\Helper;
use Acme\Service;

class App {
    public function run(int $n): string {
        $svc = new Service();
        $total = $svc->compute($n);
        $doubled = Helper::doubleValue($total);
        return $this->formatOutput($doubled);
    }

    private function formatOutput(int $v): string {
        return Helper::formatValue($v);
    }

    private function unusedPrivateHelper(int $x): int {
        return $x + 1;
    }
}
