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
        if not raw:match('^[+-]?%d+$') then return nil end
        -- Four bytes distinguish 'int' from a longer prefix. As on get(),
        -- a wrong-type side key is not a hint. Surface other server errors.
        local hint = redis.pcall('GETRANGE', KEYS[1] .. ':__type', 0, 3)
        if type(hint) == 'table' and not hint.err:match('^WRONGTYPE') then
            return nil, hint
        end
        if hint ~= 'int' then return nil end
        return (raw:gsub('^%+', ''):gsub('^(%-?)0+(%d)', '%1%2'))
    end
    if token:match('^%-?0%d') then return nil end
    if token:match('^%-?%d+$') then return token end

    -- Expand old scientific notation without rounding. Moving the decimal
    -- point left is safe only when it drops zeros (1.20e+1, 120e-1).
    local sign, mantissa, exponent = token:match('^(%-?)([%d.]+)[eE]([+-]?%d+)$')
    if not sign then return nil end
    local whole, fraction = mantissa:match('^(%d+)%.(%d+)$')
    if not whole then
        if not mantissa:match('^%d+$') then return nil end
        whole, fraction = mantissa, ''
    end
    local digits = (whole .. fraction):gsub('^0+', '')
    local power = tonumber(exponent)
    local shift = power - #fraction
    -- Stay within the exact decimal precision and scale of the KV reader.
    if #digits > 28 or #fraction > 28 or power > 28 or shift < -28 then return nil end
    if digits == '' then return '0' end
    if shift < 0 then
        if digits:sub(shift):find('[1-9]') then return nil end
        digits = digits:sub(1, shift - 1)
    else
        digits = digits .. string.rep('0', shift)
    end
    return sign .. digits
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
    local n, err = integer(current)
    if err then return err end
    result = n and add(n, result)
    if not result then return redis.error_reply('ERR value is not an integer or out of range') end
end

-- One mutation: a failed script cannot roll back a SET followed by EXPIRE.
redis.call('SET', KEYS[1], '{"__ntnt_t":"int","v":' .. result .. '}', 'KEEPTTL')
return result
