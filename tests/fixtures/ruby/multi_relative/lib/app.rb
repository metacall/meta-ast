# Application layer.
#
# Imports a sibling file in the same directory with a `./` require.
require_relative './core'

module App
  # Calls a directly imported method, so `Core` and `boot` resolve at full
  # confidence (direct, same language).
  def self.launch(label)
    Core.boot(label)
  end
end
