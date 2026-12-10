<?php

class App {
    private function helper(int $x): int {
        return $x + 1;
    }

    private function deadHelper(): int {
        return 0;
    }

    public function run(): int {
        return $this->helper(41);
    }
}
