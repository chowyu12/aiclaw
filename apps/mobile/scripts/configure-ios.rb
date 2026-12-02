# The Rust cdylib and the final Xcode application each link the embedded archive.
require 'xcodeproj'

project_path = Dir['src-tauri/gen/apple/*.xcodeproj'].fetch(0)
project = Xcodeproj::Project.open(project_path)
app = project.targets.find { |t| t.product_type == 'com.apple.product-type.application' }
abort 'Generated project has no application target' unless app
app.build_configurations.each do |config|
  existing = config.build_settings.fetch('OTHER_LDFLAGS', ['$(inherited)'])
  config.build_settings['OTHER_LDFLAGS'] = if existing.is_a?(String)
    existing.include?('-lresolv') ? existing : existing + ' -lresolv'
  else
    (existing + ['-lresolv']).uniq
  end
end
project.save
