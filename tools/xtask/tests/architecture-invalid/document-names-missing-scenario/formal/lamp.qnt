module lamp {
  var lit: bool
  action init = lit' = false
  run lampLightsTest = init.then(lit' = true)
}
