
command("hello", function(ctx)
  local args = ctx:args()
  local count = (db.get("example", "hello_count") or 0) + 1
  db.set("example", "hello_count", count)
  if args ~= "" then
    ctx:edit("Hello, <b>" .. args .. "</b>! (вызов №" .. count .. ")")
  else
    ctx:edit("Hello from ElysRust (Lua module)! chat_id=<code>"
      .. ctx:chat_id() .. "</code>, вызов №" .. count)
  end
end)

command("httpdemo", function(ctx)
  local body, err = http.get("https://example.com/")
  if not body then
    ctx:edit("http.get failed: " .. tostring(err))
    return
  end
  ctx:edit("example.com ответил, байт: <code>" .. #body .. "</code>")
end)
