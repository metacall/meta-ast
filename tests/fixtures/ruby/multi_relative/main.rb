# Program entry point.
#
# Imports the application layer with a nested `./` require. `App`/`launch`
# come from that direct import (full confidence), while `Core`/`boot` are
# reached only transitively through `app.rb` (decayed confidence).
require_relative './lib/app'

module Main
  def self.start(label)
    App.launch(label)
    Core.boot(label)
  end
end
