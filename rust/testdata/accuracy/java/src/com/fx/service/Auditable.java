package com.fx.service;

public interface Auditable {
    default String auditTag(String key) {
        return key;
    }
}
