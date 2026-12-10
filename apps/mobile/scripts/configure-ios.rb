require 'xcodeproj'
require 'json'

project_path = Dir['src-tauri/gen/apple/*.xcodeproj'].fetch(0)
project = Xcodeproj::Project.open(project_path)
app = project.targets.find { |t| t.product_type == 'com.apple.product-type.application' }
abort 'Generated project has no application target' unless app
# The final Xcode application needs the resolver when linking the Go archive.
unless ENV['AICLAW_MOBILE_KERNEL'] == 'rust'
  app.build_configurations.each do |config|
    existing = config.build_settings.fetch('OTHER_LDFLAGS', ['$(inherited)'])
    config.build_settings['OTHER_LDFLAGS'] = if existing.is_a?(String)
      existing.include?('-lresolv') ? existing : existing + ' -lresolv'
    else
      (existing + ['-lresolv']).uniq
    end
  end
end
# Permission dialogs use the language selected by iOS for the app.
strings = project.main_group.children.find { |g| g.isa == 'PBXVariantGroup' && g.name == 'InfoPlist.strings' }
strings ||= project.main_group.new_variant_group('InfoPlist.strings')
%w[en zh-Hans].each do |language|
  next if strings.children.any? { |ref| ref.name == language }
  ref = strings.new_file("../../#{language}.lproj/InfoPlist.strings")
  ref.name = language
end
project.root_object.known_regions |= %w[en zh-Hans]
app.resources_build_phase.add_file_reference(strings, true)
# Both targets need the same App Group to transfer shares while the host is closed.
share = project.targets.find { |t| t.name == 'AIClawShare' }
unless share
  share = project.new_target(:app_extension, 'AIClawShare', :ios, app.deployment_target)
  source = project.main_group.new_file('../../ios-share/ShareController.swift')
  share.source_build_phase.add_file_reference(source)
  app.add_dependency(share)
  embed = app.new_copy_files_build_phase('Embed App Extensions')
  embed.dst_subfolder_spec = '13'
  embed.add_file_reference(share.product_reference, true).settings = { 'ATTRIBUTES' => ['RemoveHeadersOnCopy'] }
end
app.build_configurations.each do |config|
  entitlements = config.build_settings['CODE_SIGN_ENTITLEMENTS']
  if entitlements && !entitlements.include?('Shared.entitlements')
    path = File.expand_path(entitlements, File.dirname(project_path))
    contents = Xcodeproj::Plist.read_from_path(path)
    contents['com.apple.security.application-groups'] = ['group.com.aiclaw.mobile']
    Xcodeproj::Plist.write_to_path(contents, path)
  else
    config.build_settings['CODE_SIGN_ENTITLEMENTS'] = '../../ios-share/Shared.entitlements'
  end
end
version = JSON.parse(File.read('package.json')).fetch('version')
# xcodeproj creates Debug/Release even when Tauri's project uses debug/release.
share.build_configurations.dup.each do |config|
  config.remove_from_project unless app.build_configuration_list[config.name]
end
share.build_configuration_list.default_configuration_name = app.build_configuration_list.default_configuration_name
app.build_configurations.each do |host|
  config = share.add_build_configuration(host.name, host.type)
  config.build_settings.merge!({
    'PRODUCT_BUNDLE_IDENTIFIER' => 'com.aiclaw.mobile.share',
    'SKIP_INSTALL' => 'YES', 'SWIFT_VERSION' => '5.0',
    'APPLICATION_EXTENSION_API_ONLY' => 'YES',
    'INFOPLIST_FILE' => '../../ios-share/Info.plist',
    'CODE_SIGN_ENTITLEMENTS' => '../../ios-share/Shared.entitlements',
    'IPHONEOS_DEPLOYMENT_TARGET' => host.build_settings.fetch('IPHONEOS_DEPLOYMENT_TARGET', app.deployment_target),
    'MARKETING_VERSION' => host.build_settings.fetch('MARKETING_VERSION', version),
    'CURRENT_PROJECT_VERSION' => host.build_settings.fetch('CURRENT_PROJECT_VERSION', version)
  })
end
project.save
