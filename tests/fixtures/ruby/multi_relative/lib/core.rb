# Core bootstrap routines.
#
# Requires a sibling-directory file with a nested `./` require.
require_relative './services/labels'

module Core
  VERSION = "1.0"

  # Calls a directly imported method, so `Labels` and `format_label`
  # resolve at full confidence (direct, same language).
  def self.boot(label)
    Labels.format_label(label)
  end
end
