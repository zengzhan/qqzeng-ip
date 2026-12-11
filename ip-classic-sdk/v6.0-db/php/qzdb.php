<?php

/**
 * qqzeng-ip 6.0 统一入口（可选，方便快速接入）
 *
 * 用法一（一行查询）:
 *   require 'qzdb.php';
 *   echo qzdb('8.8.8.8');
 *
 * 用法二（显式指定 db 路径，推荐）:
 *   require 'qzdb.php';
 *   qzdb_register('/path/to/qqzeng-ip-6.0-global.db');
 *   echo qzdb('58.213.198.68');
 *
 * 用法三（批量，走整数入口更快）:
 *   foreach ($ips as $ip) { echo qzdb($ip), "\n"; }
 *
 * 路径查找顺序:
 *   1. qzdb_register() 显式注册
 *   2. 环境变量 QZDB_PATH
 *   3. IpDbSearch::findDbPath()（同目录 / data / dada 下的各版本目录）
 *
 * 说明: 本文件只是薄封装，真正的实现全在 src/IpDbSearch.php。
 *       不想引入全局函数时，直接 require src/IpDbSearch.php 用类即可。
 *
 * 兼容: PHP 5.4+（不使用任何 7.x 语法）
 */

require_once dirname(__FILE__) . '/src/IpDbSearch.php';

if (!function_exists('qzdb_register')) {
    /**
     * 注册 db 路径（同一进程内只需调一次）。
     *
     * @param string $dbPath .db 文件路径
     * @return bool
     */
    function qzdb_register($dbPath)
    {
        $GLOBALS['__qzdb_path'] = $dbPath;
        return is_file($dbPath);
    }
}

if (!function_exists('qzdb_reset')) {
    /** 清空实例（切换 db 或测试用）。 */
    function qzdb_reset()
    {
        unset($GLOBALS['__qzdb_path'], $GLOBALS['__qzdb_inst']);
        Qqzeng\Ip\IpDbSearch::resetPool();
    }
}

if (!function_exists('qzdb_db')) {
    /**
     * 取搜索实例（进程内复用，不会重复加载）。
     *
     * @return Qqzeng\Ip\IpDbSearch
     */
    function qzdb_db()
    {
        if (!isset($GLOBALS['__qzdb_inst'])) {
            $path = null;
            if (!empty($GLOBALS['__qzdb_path'])) {
                $path = $GLOBALS['__qzdb_path'];
            } else {
                $env = getenv('QZDB_PATH');
                if ($env !== false && $env !== '') {
                    $path = $env;
                }
            }
            if ($path === null) {
                $path = Qqzeng\Ip\IpDbSearch::findDbPath();
                if ($path === null) {
                    throw new RuntimeException(
                        'qzdb: 找不到 ' . Qqzeng\Ip\IpDbSearch::DB_FILE_NAME
                        . '；请用 qzdb_register() 指定路径或设置 QZDB_PATH'
                    );
                }
            }
            $GLOBALS['__qzdb_inst'] = Qqzeng\Ip\IpDbSearch::fromPath($path);
        }
        return $GLOBALS['__qzdb_inst'];
    }
}

if (!function_exists('qzdb')) {
    /**
     * 查询 IP 地理位置。未命中/非法返回 ''。
     *
     * @param string $ip
     * @return string  continent|country|province|city|district|isp|areaCode|countryEn|isoCode|longitude|latitude
     */
    function qzdb($ip)
    {
        return qzdb_db()->find($ip);
    }
}

if (!function_exists('qzdb_uint')) {
    /**
     * 整数查询（批量场景比字符串入口快约 30%）。
     *
     * @param int $ipInt uint32；32 位平台上传负数同样正确
     * @return string
     */
    function qzdb_uint($ipInt)
    {
        return qzdb_db()->findUint($ipInt);
    }
}

if (!function_exists('qzdb_field')) {
    /**
     * 取单个字段，避免 split 整串。
     *
     * @param string $ip
     * @param int    $index 0=continent 1=country 2=province 3=city 4=district
     *                      5=isp 6=areaCode 7=countryEn 8=isoCode 9=longitude 10=latitude
     * @return string
     */
    function qzdb_field($ip, $index)
    {
        return qzdb_db()->findField($ip, $index);
    }
}
