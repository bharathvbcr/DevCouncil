<?php

namespace Service;

use Store\DataStore;
use Util\MathUtil;

class AppService
{
    private DataStore $store;

    public function __construct(DataStore $store)
    {
        $this->store = $store;
    }

    public function loadItem(string $key): string
    {
        $math = new MathUtil();
        $total = $math->add(1, 2);
        $store = new DataStore();
        return $store->fetch($key . $total);
    }
}
