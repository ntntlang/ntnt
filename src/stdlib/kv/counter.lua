-- Redis scripts run with double-precision numbers. Keep the complete counter
-- as decimal text, including in the reply. Only convert bounded pieces to Lua.
local function in_range(sign, digits)
    local limit = sign == '-' and '9223372036854775808' or '9223372036854775807'
    return #digits < 19 or (#digits == 19 and digits <= limit)
end

-- Match whole records from the integer writers. cjson.decode
-- would discard duplicate keys and round numbers before we can check them.
local function integer(raw)
    -- Even a signed 19-digit mantissa with an exponent and the type tag
    -- fits in 64 bytes. Never scan or capture an arbitrarily large value.
    if #raw > 64 then return nil end
    local token = raw:match('^{"__ntnt_t":"int","v":([^,}]+)}$')
               or raw:match('^{"v":([^,}]+),"__ntnt_t":"int"}$')
    if not token then
        -- Old two-key records have a type hint. Without it, even "42" is text.
        if raw:match('^[+-]?%d+$') and redis.call('GET', KEYS[1] .. ':__type') == 'int' then
            return raw:gsub('^%+', ''):gsub('^(%-?)0+(%d)', '%1%2')
        end
        return nil
    end
    if token:match('^%-?%d+$') and not token:match('^%-?0%d') then return token end

    -- Earlier cjson writers emitted e.g. 1e+14 and -1.2e+14. Expand the
    -- digits, never a rounded mantissa. Bound the exponent before string.rep.
    local first, fraction, exponent = token:match('^(%-?[1-9])%.(%d+)[eE]%+?(%d+)$')
    if not first then
        first, exponent = token:match('^(%-?[1-9])[eE]%+?(%d+)$')
        fraction = ''
    end
    if not first or #exponent > 2 then return nil end
    local places = tonumber(exponent)
    if places < #fraction or places > 18 then return nil end
    return first .. fraction .. string.rep('0', places - #fraction)
end

-- Split at nine decimal places. Even the sum of two high parts fits in
-- 11 digits, so both additions and the carry are exact.
local function split(n)
    local sign, digits = n:match('^(%-?)(%d+)$')
    if not in_range(sign, digits) then return nil end
    local factor = sign == '-' and -1 or 1
    local high = tonumber(digits:sub(1, -10)) or 0
    return factor * high, factor * tonumber(digits:sub(-9))
end

local function add(a, b)
    local ah, al = split(a)
    if not ah then return nil end
    local bh, bl = split(b) -- ARGV[1] is an i64 supplied by Rust
    local base = 1000000000
    local low = al + bl
    local carry = math.floor(low / base)
    local high = ah + bh + carry
    low = low - carry * base
    -- The remainder is nonnegative. Undo the borrow for negative results.
    local sign = high < 0 and '-' or ''
    if high < 0 then
        high = -high
        if low > 0 then high, low = high - 1, base - low end
    end
    local digits = high == 0 and string.format('%d', low) or string.format('%.0f%09d', high, low)
    if in_range(sign, digits) then return sign .. digits end
end

local current = redis.call('GET', KEYS[1])
local result = ARGV[1]
if current then
    local n = integer(current)
    result = n and add(n, result)
    if not result then return redis.error_reply('ERR value is not an integer or out of range') end
end

-- One mutation: a failed script cannot roll back a SET followed by EXPIRE.
redis.call('SET', KEYS[1], '{"__ntnt_t":"int","v":' .. result .. '}', 'KEEPTTL')
return result
