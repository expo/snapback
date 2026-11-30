use personas alice
table notes:
  wireKey: text <=384
  unique byWireKey: wireKey
  title: text <=192
  body: text <=768
  bodyBytes: int
  public 'Numbered Notes fixture'
  insert <- allow
  update <- allow
  delete <- allow
  sync public

mutation addNote(key: text <=384, title: text <=12288, bytes: int):
  require bytes <= 64 and count(title) <= 192 else TITLE_TOO_LONG
  require not exists notes[wireKey = key] else ID_ALREADY_EXISTS
  insert notes { wireKey: key, title: slice(title, 0, 192), body: '', bodyBytes: 0 }
  return true

mutation replaceTitle(key: text <=384, title: text <=12288, bytes: int):
  require bytes <= 64 and count(title) <= 192 else TITLE_TOO_LONG
  require exists notes[wireKey = key] else MISSING_NOTE
  update notes[wireKey = key] { title: slice(title, 0, 192) }
  return true

mutation removeNote(key: text <=384):
  if not exists notes[wireKey = key]:
    return false
  delete notes[wireKey = key]
  return true

mutation appendBody(key: text <=384, text: text <=12288, bytes: int):
  old = notes[wireKey = key] ! else MISSING_NOTE
  size = old.bodyBytes + bytes
  body = old.body + text
  require size <= 256 and count(body) <= 768 else BODY_TOO_LONG
  update notes[wireKey = key] { body: slice(body, 0, 768), bodyBytes: size }
  return true
