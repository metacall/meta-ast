# Label formatting service.
#
# Reaches the helpers package with a parent-relative require: from
# `lib/services`, `..` steps up to `lib/` before descending into `helpers`.
# This is the case that only resolves once the specifier's `..` is folded, so
# the path matches the discovered file path.
require_relative '../helpers/utils'

module Labels
  # Delegates to a directly imported helper, so `Utils` and `sanitize`
  # resolve at full confidence.
  def self.format_label(label)
    Helpers::Utils.sanitize(label)
  end
end
