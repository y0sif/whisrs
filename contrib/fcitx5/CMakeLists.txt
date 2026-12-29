cmake_minimum_required(VERSION 3.16)
project(whisrs-fcitx5 LANGUAGES CXX)

find_package(Fcitx5Core 5.1.22 REQUIRED)
find_package(Fcitx5ModuleDBus REQUIRED)

add_library(whisrs MODULE whisrs.cpp)
target_compile_features(whisrs PRIVATE cxx_std_20)
target_link_libraries(whisrs PRIVATE Fcitx5::Core Fcitx5::Module::DBus)
set_target_properties(whisrs PROPERTIES PREFIX "")

install(TARGETS whisrs LIBRARY DESTINATION "${FCITX_INSTALL_ADDONDIR}")
install(FILES whisrs.conf DESTINATION "${FCITX_INSTALL_PKGDATADIR}/addon")
