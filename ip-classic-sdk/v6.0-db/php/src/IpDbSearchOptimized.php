<?php

/**
 * @deprecated 1.1.0 IpDbSearchOptimized 已与 IpDbSearch 合并为同一实现
 *             (惰性零预解析 + packed 字符串偏移表均为默认行为)。
 *             请改用 IpDbSearch::getInstance()。
 */

namespace Qqzeng\Ip;

class IpDbSearchOptimized extends IpDbSearch
{
    /** @deprecated 请使用 IpDbSearch::getInstance()。 */
    public static function getInstance()
    {
        return IpDbSearch::getInstance();
    }
}
