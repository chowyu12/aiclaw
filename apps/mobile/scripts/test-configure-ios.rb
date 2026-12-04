require 'xcodeproj'
require 'tmpdir'
require 'fileutils'
require 'json'
require 'rbconfig'

script = File.expand_path('configure-ios.rb', __dir__)
Dir.mktmpdir do |dir|
  Dir.chdir(dir) do
    path = 'src-tauri/gen/apple/Mobile.xcodeproj'
    FileUtils.mkdir_p(File.dirname(path))
    project = Xcodeproj::Project.new(path)
    app = project.new_target(:application, 'Mobile', :ios, '15.0')
    # Tauri's XcodeGen template uses lowercase configuration names.
    [project.root_object, app].each do |target|
      target.build_configuration_list.build_configurations.each { |c| c.name = c.name.downcase }
      target.build_configuration_list.default_configuration_name = 'release'
    end
    project.save
    File.write('package.json', JSON.generate(version: '1.2.3'))
    2.times { system(RbConfig.ruby, script, exception: true) }
    project = Xcodeproj::Project.open(path)
    share = project.targets.find { |t| t.name == 'AIClawShare' }
    raise 'Share extension configuration mismatch' unless share.build_configurations.map(&:name).sort == %w[debug release]
    raise 'Wrong default configuration' unless share.build_configuration_list.default_configuration_name == 'release'
    share.build_configurations.each do |config|
      raise 'Unconfigured extension' unless config.build_settings['MARKETING_VERSION'] == '1.2.3'
    end
  end
end
