# String helpers shared across the project.
module Helpers
  # Small, dependency-free text utilities.
  module Utils
    # Return the label unchanged; a deliberately trivial leaf with no calls.
    def self.sanitize(label)
      label
    end
  end
end
