<?php

namespace Store;

class DataStore
{
    public function fetch(string $key): string
    {
        return $this->normalize($key);
    }

    private function normalize(string $key): string
    {
        return trim($key);
    }

    private function deadCleanup(): string
    {
        return '';
    }
}
